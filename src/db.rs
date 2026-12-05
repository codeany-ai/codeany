//! The SQLite store behind [`crate::threads::Store`].
//!
//! Threads are kept whole in memory; saving compares each thread and item
//! with what was last written and writes only the rows that changed, so a
//! save after a turn touches a few rows instead of rewriting everything.
//! WAL mode lets a dev build and the installed app share the database.

use std::{
    cell::RefCell,
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash as _, Hasher as _},
    path::Path,
    sync::{Mutex, OnceLock, mpsc},
};

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tasks::{Owner, RunStatus, ScheduledTask, Target};
use crate::threads::Thread;

const SCHEMA: &str = "
    PRAGMA journal_mode = WAL;
    CREATE TABLE IF NOT EXISTS settings (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS threads (
        id INTEGER PRIMARY KEY,
        updated_at INTEGER NOT NULL,
        meta TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS items (
        thread_id INTEGER NOT NULL,
        seq INTEGER NOT NULL,
        data TEXT NOT NULL,
        PRIMARY KEY (thread_id, seq)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS scheduled_tasks (
        id TEXT PRIMARY KEY,
        owner TEXT NOT NULL,
        thread_id INTEGER,
        enabled INTEGER NOT NULL,
        next_run_at INTEGER,
        updated_at INTEGER NOT NULL,
        data TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS scheduled_tasks_due
        ON scheduled_tasks (next_run_at) WHERE enabled = 1 AND next_run_at IS NOT NULL;
    CREATE INDEX IF NOT EXISTS scheduled_tasks_owner ON scheduled_tasks (owner);
    CREATE INDEX IF NOT EXISTS scheduled_tasks_thread ON scheduled_tasks (thread_id) WHERE thread_id IS NOT NULL;
    CREATE TABLE IF NOT EXISTS task_runs (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        task_id TEXT NOT NULL,
        due_at INTEGER,
        started_at INTEGER NOT NULL,
        finished_at INTEGER,
        status TEXT NOT NULL,
        error TEXT,
        thread_id INTEGER,
        UNIQUE (task_id, due_at)
    );
    CREATE INDEX IF NOT EXISTS task_runs_task ON task_runs (task_id, started_at);
    CREATE TABLE IF NOT EXISTS integrations (
        provider TEXT PRIMARY KEY,
        enabled INTEGER NOT NULL DEFAULT 0,
        config TEXT NOT NULL DEFAULT '{}',
        secrets TEXT NOT NULL DEFAULT '{}',
        updated_at INTEGER NOT NULL
    );
";

/// One integration provider row stored in the `integrations` table.
/// Non-secret settings live in `config`; API keys / tokens live in `secrets`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct IntegrationRecord {
    pub provider: String,
    pub enabled: bool,
    pub config: Value,
    pub secrets: Value,
    pub updated_at: i64,
}

/// How long a task's runs are kept.
const RUN_HISTORY_SECS: i64 = 90 * 24 * 60 * 60;

/// What was last written for a thread: its metadata and each item, hashed.
#[derive(Default)]
struct Written {
    meta: u64,
    items: Vec<u64>,
}

pub struct Db {
    conn: Connection,
    written: RefCell<HashMap<u64, Written>>,
    settings: RefCell<HashMap<String, u64>>,
    /// Each scheduled task as last read or written, hashed.
    tasks: RefCell<HashMap<String, u64>>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Db")
    }
}

fn hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// A thread's fields without its items, which have their own table.
fn thread_meta(thread: &Thread) -> String {
    let mut value = serde_json::to_value(thread).unwrap_or(Value::Null);
    if let Some(map) = value.as_object_mut() {
        map.remove("items");
    }
    value.to_string()
}

/// Threads written on a thread of their own, so saving never holds up the
/// window: the UI hands over a snapshot, the writer serializes, compares and
/// writes it. Snapshots that queue up while one is written collapse into
/// the newest.
struct Writer {
    tx: mpsc::Sender<Job>,
}

enum Job {
    Save(Vec<Thread>),
    Flush(mpsc::Sender<()>),
}

static WRITER: OnceLock<Mutex<Writer>> = OnceLock::new();

/// Write threads from now on through a background connection to `path`,
/// starting from what `db` has read or written.
pub fn start_writer(db: &Db, path: &Path) {
    let Ok(own) = Db::open(path) else { return };
    *own.written.borrow_mut() = std::mem::take(&mut *db.written.borrow_mut());
    let (tx, rx) = mpsc::channel::<Job>();
    let spawned = std::thread::Builder::new().name("codeany-db".into()).spawn(move || {
        while let Ok(job) = rx.recv() {
            let mut latest = None;
            let mut flushes = Vec::new();
            for job in std::iter::once(job).chain(rx.try_iter()) {
                match job {
                    Job::Save(threads) => latest = Some(threads),
                    Job::Flush(done) => flushes.push(done),
                }
            }
            if let Some(threads) = latest {
                if let Err(err) = own.save_threads(&threads) {
                    eprintln!("codeany: saving threads failed: {err}");
                }
            }
            for done in flushes {
                let _ = done.send(());
            }
        }
    });
    if spawned.is_ok() {
        let _ = WRITER.set(Mutex::new(Writer { tx }));
    }
}

/// Queue a save; false when there is no writer (then save in place).
pub fn save_in_background(threads: Vec<Thread>) -> bool {
    WRITER
        .get()
        .is_some_and(|writer| writer.lock().unwrap().tx.send(Job::Save(threads)).is_ok())
}

/// Wait (up to a few seconds) for queued saves to reach the disk.
pub fn flush() {
    let Some(writer) = WRITER.get() else { return };
    let (done, wait) = mpsc::channel();
    if writer.lock().unwrap().tx.send(Job::Flush(done)).is_ok() {
        let _ = wait.recv_timeout(std::time::Duration::from_secs(5));
    }
}

impl Db {
    pub fn open(path: &Path) -> rusqlite::Result<Db> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Db {
            conn,
            written: RefCell::default(),
            settings: RefCell::default(),
            tasks: RefCell::default(),
        })
    }

    pub fn setting<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<T> {
        let text: String = self
            .conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| row.get(0))
            .optional()
            .ok()??;
        self.settings.borrow_mut().insert(key.to_string(), hash(&text));
        serde_json::from_str(&text).ok()
    }

    pub fn set_setting<T: serde::Serialize>(&self, key: &str, value: &T) {
        let Ok(text) = serde_json::to_string(value) else { return };
        let digest = hash(&text);
        if self.settings.borrow().get(key) == Some(&digest) {
            return;
        }
        if self
            .conn
            .execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, text],
            )
            .is_ok()
        {
            self.settings.borrow_mut().insert(key.to_string(), digest);
        }
    }

    pub fn load_integration(&self, provider: &str) -> Option<IntegrationRecord> {
        self.conn
            .query_row(
                "SELECT provider, enabled, config, secrets, updated_at FROM integrations WHERE provider = ?1",
                [provider],
                |row| {
                    let config_str: String = row.get(2)?;
                    let secrets_str: String = row.get(3)?;
                    Ok(IntegrationRecord {
                        provider: row.get(0)?,
                        enabled: row.get::<_, i64>(1)? != 0,
                        config: serde_json::from_str(&config_str).unwrap_or_else(|_| Value::Object(Default::default())),
                        secrets: serde_json::from_str(&secrets_str).unwrap_or_else(|_| Value::Object(Default::default())),
                        updated_at: row.get(4)?,
                    })
                },
            )
            .optional()
            .ok()?
    }

    #[allow(dead_code)]
    pub fn list_integrations(&self) -> Vec<IntegrationRecord> {
        let Ok(mut stmt) = self
            .conn
            .prepare("SELECT provider, enabled, config, secrets, updated_at FROM integrations ORDER BY provider")
        else {
            return Vec::new();
        };
        stmt.query_map([], |row| {
            let config_str: String = row.get(2)?;
            let secrets_str: String = row.get(3)?;
            Ok(IntegrationRecord {
                provider: row.get(0)?,
                enabled: row.get::<_, i64>(1)? != 0,
                config: serde_json::from_str(&config_str).unwrap_or_else(|_| Value::Object(Default::default())),
                secrets: serde_json::from_str(&secrets_str).unwrap_or_else(|_| Value::Object(Default::default())),
                updated_at: row.get(4)?,
            })
        })
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
    }

    pub fn save_integration(
        &self,
        provider: &str,
        enabled: bool,
        config: &Value,
        secrets: &Value,
    ) -> rusqlite::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        let config_str = serde_json::to_string(config).unwrap_or_else(|_| "{}".into());
        let secrets_str = serde_json::to_string(secrets).unwrap_or_else(|_| "{}".into());
        self.conn.execute(
            "INSERT INTO integrations (provider, enabled, config, secrets, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(provider) DO UPDATE SET
                 enabled = excluded.enabled,
                 config = excluded.config,
                 secrets = excluded.secrets,
                 updated_at = excluded.updated_at",
            params![provider, enabled as i64, config_str, secrets_str, now],
        )?;
        Ok(())
    }

    pub fn delete_integration(&self, provider: &str) -> rusqlite::Result<()> {
        self.conn.execute("DELETE FROM integrations WHERE provider = ?1", [provider])?;
        Ok(())
    }

    /// Every scheduled task, in the order they were made.
    pub fn load_tasks(&self) -> Vec<ScheduledTask> {
        let Ok(mut stmt) = self.conn.prepare("SELECT data FROM scheduled_tasks ORDER BY rowid") else {
            return Vec::new();
        };
        let texts: Vec<String> =
            stmt.query_map([], |row| row.get(0)).map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default();
        let mut written = self.tasks.borrow_mut();
        written.clear();
        texts
            .iter()
            .filter_map(|text| {
                let task = serde_json::from_str::<ScheduledTask>(text).ok()?;
                written.insert(task.id.clone(), hash(text));
                Some(task)
            })
            .collect()
    }

    /// Changes whenever a task row is added, written or removed, by any
    /// process: a cheap way to tell that [`Db::load_tasks`] would differ.
    pub fn tasks_stamp(&self) -> (i64, i64) {
        self.conn
            .query_row("SELECT COUNT(*), COALESCE(MAX(updated_at), 0) FROM scheduled_tasks", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap_or_default()
    }

    /// Write the task rows that changed and remove the ones gone, with
    /// their runs. A task this process never saw is left alone, so one
    /// another process just added survives.
    pub fn save_tasks(&self, tasks: &[ScheduledTask]) -> rusqlite::Result<()> {
        let mut written = self.tasks.borrow_mut();
        let now = chrono::Utc::now().timestamp_millis();
        let tx = self.conn.unchecked_transaction()?;
        for task in tasks {
            let data = serde_json::to_string(task).unwrap_or_default();
            let digest = hash(&data);
            if written.get(&task.id) == Some(&digest) {
                continue;
            }
            let owner = match &task.owner {
                Owner::User => "user".to_string(),
                Owner::Bot(id) => format!("bot:{id}"),
            };
            let thread = match task.target {
                Target::Thread(id) => Some(id as i64),
                Target::NewThread | Target::Bot(_) | Target::Group(_) => None,
            };
            tx.execute(
                "INSERT INTO scheduled_tasks (id, owner, thread_id, enabled, next_run_at, updated_at, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET owner = excluded.owner, thread_id = excluded.thread_id,
                     enabled = excluded.enabled, next_run_at = excluded.next_run_at,
                     updated_at = excluded.updated_at, data = excluded.data",
                params![task.id, owner, thread, task.enabled, task.next_run_at, now, data],
            )?;
            written.insert(task.id.clone(), digest);
        }
        let gone: Vec<String> = written.keys().filter(|id| !tasks.iter().any(|task| &task.id == *id)).cloned().collect();
        for id in gone {
            tx.execute("DELETE FROM scheduled_tasks WHERE id = ?1", [&id])?;
            tx.execute("DELETE FROM task_runs WHERE task_id = ?1", [&id])?;
            written.remove(&id);
        }
        tx.commit()
    }

    /// Open a run of task `task`: the one its schedule called for at
    /// `due_at`, or one started by hand (`None`). `Ok(None)` when another
    /// process already took that scheduled run: several CodeAny on one
    /// database each have a clock, and this keeps a run from starting twice.
    pub fn begin_task_run(&self, task: &str, due_at: Option<i64>, now: i64) -> rusqlite::Result<Option<i64>> {
        self.conn.execute("DELETE FROM task_runs WHERE started_at < ?1", [now - RUN_HISTORY_SECS])?;
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO task_runs (task_id, due_at, started_at, status) VALUES (?1, ?2, ?3, 'running')",
            params![task, due_at, now],
        )?;
        Ok((inserted == 1).then(|| self.conn.last_insert_rowid()))
    }

    /// Record how run `run` ended.
    pub fn finish_task_run(&self, run: i64, status: RunStatus, error: Option<&str>, thread: Option<u64>, now: i64) {
        let _ = self.conn.execute(
            "UPDATE task_runs SET status = ?2, error = ?3, thread_id = ?4, finished_at = ?5 WHERE id = ?1",
            params![run, status.as_str(), error, thread.map(|id| id as i64), now],
        );
    }

    /// Record a run that did not happen: skipped as missed, at `due_at`.
    pub fn record_missed_run(&self, task: &str, due_at: i64, error: &str, now: i64) {
        let _ = self.conn.execute(
            "INSERT OR IGNORE INTO task_runs (task_id, due_at, started_at, finished_at, status, error)
             VALUES (?1, ?2, ?3, ?3, ?4, ?5)",
            params![task, due_at, now, RunStatus::Missed.as_str(), error],
        );
    }

    /// Close the runs of `task` left open by a process that quit.
    pub fn fail_open_task_runs(&self, task: &str, error: &str, now: i64) {
        let _ = self.conn.execute(
            "UPDATE task_runs SET status = ?2, error = ?3, finished_at = ?4 WHERE task_id = ?1 AND status = 'running'",
            params![task, RunStatus::Failed.as_str(), error, now],
        );
    }

    /// Store a migrated SSH record and its receipt in the same transaction.
    /// An SSH disconnect after commit can safely replay the import.
    pub fn save_ssh_import(&self, key: &str, digest: &str, thread: Option<&Thread>, workspaces: Option<&[crate::threads::Workspace]>) -> anyhow::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        if let Some(t) = thread {
            tx.execute("INSERT OR REPLACE INTO threads (id,updated_at,meta) VALUES (?1,?2,?3)",
                params![t.id as i64, t.updated_at as i64, thread_meta(t)])?;
            tx.execute("DELETE FROM items WHERE thread_id = ?1", [t.id as i64])?;
            let mut item = tx.prepare("INSERT INTO items (thread_id,seq,data) VALUES (?1,?2,?3)")?;
            for (seq, data) in t.items.iter().enumerate() {
                item.execute(params![t.id as i64, seq as i64, serde_json::to_string(data)?])?;
            }
        }
        if let Some(workspaces) = workspaces {
            tx.execute("INSERT OR REPLACE INTO settings (key,value) VALUES ('workspaces',?1)",
                [serde_json::to_string(workspaces)?])?;
        }
        tx.execute("INSERT OR REPLACE INTO settings (key,value) VALUES (?1,?2)", params![key, serde_json::to_string(digest)?])?;
        tx.commit()?;
        Ok(())
    }

    /// Every thread, newest first.
    pub fn load_threads(&self) -> Vec<Thread> {
        let mut threads = Vec::new();
        let Ok(mut stmt) = self.conn.prepare("SELECT id, meta FROM threads ORDER BY updated_at DESC") else {
            return threads;
        };
        let rows: Vec<(i64, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map(|rows| rows.filter_map(Result::ok).collect())
            .unwrap_or_default();
        let Ok(mut items_stmt) = self
            .conn
            .prepare("SELECT data FROM items WHERE thread_id = ?1 ORDER BY seq")
        else {
            return threads;
        };
        let mut written = self.written.borrow_mut();
        for (id, meta) in rows {
            let item_texts: Vec<String> = items_stmt
                .query_map([id], |row| row.get(0))
                .map(|rows| rows.filter_map(Result::ok).collect())
                .unwrap_or_default();
            let mut value: Value = match serde_json::from_str(&meta) {
                Ok(value) => value,
                Err(_) => continue,
            };
            value["items"] = Value::Array(
                item_texts
                    .iter()
                    .filter_map(|text| serde_json::from_str(text).ok())
                    .collect(),
            );
            let Ok(thread) = serde_json::from_value::<Thread>(value) else { continue };
            written.insert(
                thread.id,
                Written {
                    meta: hash(&meta),
                    items: item_texts.iter().map(|t| hash(t)).collect(),
                },
            );
            threads.push(thread);
        }
        threads
    }

    /// Write what changed since the last save. Threads this process never
    /// saw are left alone, so another process's new threads survive.
    pub fn save_threads(&self, threads: &[Thread]) -> rusqlite::Result<()> {
        let mut written = self.written.borrow_mut();
        let tx = self.conn.unchecked_transaction()?;
        for thread in threads {
            let entry = written.entry(thread.id).or_default();
            let meta = thread_meta(thread);
            let meta_hash = hash(&meta);
            if entry.meta != meta_hash {
                tx.execute(
                    "INSERT INTO threads (id, updated_at, meta) VALUES (?1, ?2, ?3)
                     ON CONFLICT(id) DO UPDATE SET updated_at = excluded.updated_at, meta = excluded.meta",
                    params![thread.id as i64, thread.updated_at as i64, meta],
                )?;
                entry.meta = meta_hash;
            }
            for (seq, item) in thread.items.iter().enumerate() {
                let text = serde_json::to_string(item).unwrap_or_default();
                let digest = hash(&text);
                if entry.items.get(seq) == Some(&digest) {
                    continue;
                }
                tx.execute(
                    "INSERT INTO items (thread_id, seq, data) VALUES (?1, ?2, ?3)
                     ON CONFLICT(thread_id, seq) DO UPDATE SET data = excluded.data",
                    params![thread.id as i64, seq as i64, text],
                )?;
                if seq < entry.items.len() {
                    entry.items[seq] = digest;
                } else {
                    entry.items.push(digest);
                }
            }
            if entry.items.len() > thread.items.len() {
                tx.execute(
                    "DELETE FROM items WHERE thread_id = ?1 AND seq >= ?2",
                    params![thread.id as i64, thread.items.len() as i64],
                )?;
                entry.items.truncate(thread.items.len());
            }
        }
        // Threads this process wrote before and has since deleted.
        let gone: Vec<u64> = written
            .keys()
            .filter(|id| !threads.iter().any(|t| t.id == **id))
            .copied()
            .collect();
        for id in gone {
            tx.execute("DELETE FROM items WHERE thread_id = ?1", [id as i64])?;
            tx.execute("DELETE FROM threads WHERE id = ?1", [id as i64])?;
            written.remove(&id);
        }
        tx.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::threads::ChatItem;

    fn temp_db(name: &str) -> (Db, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("codeany-db-test-{name}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (Db::open(&path).unwrap(), path)
    }

    #[test]
    fn round_trips_and_writes_only_changes() {
        let (db, path) = temp_db("roundtrip");
        let mut thread = Thread::new(None, "codex".into(), "full".into());
        thread.items.push(ChatItem::User("hi".into()));
        thread.items.push(ChatItem::Assistant("he".into()));
        db.save_threads(std::slice::from_ref(&thread)).unwrap();

        // Streaming grows the last item; one row changes, one is appended.
        if let Some(ChatItem::Assistant(text)) = thread.items.last_mut() {
            text.push_str("llo");
        }
        thread.items.push(ChatItem::Error("oops".into()));
        db.save_threads(std::slice::from_ref(&thread)).unwrap();

        let reopened = Db::open(&path).unwrap();
        let loaded = reopened.load_threads();
        assert_eq!(loaded.len(), 1);
        assert!(matches!(&loaded[0].items[1], ChatItem::Assistant(t) if t == "hello"));
        assert_eq!(loaded[0].items.len(), 3);

        // Deleting in this process removes the rows.
        reopened.save_threads(&[]).unwrap();
        assert!(Db::open(&path).unwrap().load_threads().is_empty());
        let _ = std::fs::remove_file(path);
    }

    fn task(title: &str) -> ScheduledTask {
        ScheduledTask::new(
            title.into(),
            "prompt".into(),
            crate::tasks::Schedule::every(3600),
            Target::NewThread,
            crate::tasks::RunContext::default(),
        )
    }

    #[test]
    fn a_scheduled_run_is_claimed_once() {
        let (a, path) = temp_db("claim");
        let b = Db::open(&path).unwrap();
        let run = a.begin_task_run("task", Some(1_000), 1_000).unwrap();
        assert!(run.is_some());
        assert_eq!(b.begin_task_run("task", Some(1_000), 1_001).unwrap(), None);
        assert_eq!(a.begin_task_run("task", Some(1_000), 1_002).unwrap(), None);
        // The next time, and another task's same time, are theirs to take.
        assert!(b.begin_task_run("task", Some(2_000), 2_000).unwrap().is_some());
        assert!(b.begin_task_run("other", Some(1_000), 1_000).unwrap().is_some());
        // Runs started by hand never collide.
        assert!(a.begin_task_run("task", None, 3_000).unwrap().is_some());
        assert!(a.begin_task_run("task", None, 3_000).unwrap().is_some());

        a.finish_task_run(run.unwrap(), RunStatus::Failed, Some("offline"), Some(7), 1_500);
        let row: (String, String, i64, i64) = b
            .conn
            .query_row("SELECT status, error, thread_id, finished_at FROM task_runs WHERE id = ?1", [run.unwrap()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap();
        assert_eq!(row, ("failed".into(), "offline".into(), 7, 1_500));
        // A skipped time is on record too, and cannot be run after all.
        a.record_missed_run("task", 5_000, "asleep", 6_000);
        assert_eq!(b.begin_task_run("task", Some(5_000), 6_001).unwrap(), None);
        // Old runs go, so the table stays small.
        a.begin_task_run("task", Some(9_000), RUN_HISTORY_SECS + 9_000).unwrap();
        let left: i64 = a.conn.query_row("SELECT COUNT(*) FROM task_runs", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn tasks_are_rows_written_one_at_a_time() {
        let (a, path) = temp_db("tasks");
        let b = Db::open(&path).unwrap();
        let mut first = task("first");
        let second = task("second");
        a.save_tasks(&[first.clone(), second.clone()]).unwrap();
        assert_eq!(b.load_tasks(), vec![first.clone(), second.clone()]);
        let stamp = b.tasks_stamp();

        // An unchanged save writes nothing; a change writes that row only.
        a.save_tasks(&[first.clone(), second.clone()]).unwrap();
        assert_eq!(b.tasks_stamp(), stamp);
        first.enabled = false;
        first.target = Target::Thread(42);
        first.owner = Owner::Bot("grok".into());
        std::thread::sleep(std::time::Duration::from_millis(2));
        a.save_tasks(&[first.clone(), second.clone()]).unwrap();
        assert_ne!(b.tasks_stamp(), stamp);
        let row: (String, i64, bool) = b
            .conn
            .query_row("SELECT owner, thread_id, enabled FROM scheduled_tasks WHERE id = ?1", [&first.id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(row, ("bot:grok".into(), 42, false));

        // `b` adds one `a` never saw: `a` saving its own list leaves it be.
        let third = task("third");
        let mut theirs = b.load_tasks();
        theirs.push(third.clone());
        b.save_tasks(&theirs).unwrap();
        a.save_tasks(&[first.clone(), second.clone()]).unwrap();
        assert_eq!(a.load_tasks().len(), 3);

        // Deleting a task takes its runs along.
        a.begin_task_run(&second.id, Some(1_000), 1_000).unwrap();
        a.save_tasks(&[first, third]).unwrap();
        assert_eq!(b.load_tasks().len(), 2);
        let runs: i64 = b.conn.query_row("SELECT COUNT(*) FROM task_runs", [], |r| r.get(0)).unwrap();
        assert_eq!(runs, 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn another_process_threads_survive_a_save() {
        let (a, path) = temp_db("two");
        let b = Db::open(&path).unwrap();
        let mine = Thread::new(None, "claude".into(), "full".into());
        let mut theirs = Thread::new(None, "codex".into(), "full".into());
        theirs.id += 1;
        a.save_threads(std::slice::from_ref(&mine)).unwrap();
        b.save_threads(std::slice::from_ref(&theirs)).unwrap();
        // `a` never saw `theirs`, so saving its own list must not drop it.
        a.save_threads(std::slice::from_ref(&mine)).unwrap();
        assert_eq!(Db::open(&path).unwrap().load_threads().len(), 2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn integrations_store_config_and_secrets_by_provider() {
        let (db, path) = temp_db("integrations");
        assert!(db.load_integration("connany").is_none());
        db.save_integration(
            "connany",
            true,
            &serde_json::json!({ "base_url": "https://connany.example.com", "user_id": "u1" }),
            &serde_json::json!({ "api_key": "cn_live_secret" }),
        )
        .unwrap();
        let rec = db.load_integration("connany").unwrap();
        assert!(rec.enabled);
        assert_eq!(rec.config["base_url"], "https://connany.example.com");
        assert_eq!(rec.secrets["api_key"], "cn_live_secret");
        assert_eq!(db.list_integrations().len(), 1);

        db.save_integration(
            "connany",
            false,
            &serde_json::json!({ "base_url": "https://connany.example.com", "user_id": "u1" }),
            &serde_json::json!({ "api_key": "cn_live_secret" }),
        )
        .unwrap();
        assert!(!db.load_integration("connany").unwrap().enabled);

        db.delete_integration("connany").unwrap();
        assert!(db.load_integration("connany").is_none());
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod bench {
    /// `CODEANY_BENCH_DB=path cargo test db::bench -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn save_cost() {
        let Ok(path) = std::env::var("CODEANY_BENCH_DB") else { return };
        let db = super::Db::open(std::path::Path::new(&path)).unwrap();
        let threads = db.load_threads();
        let t = std::time::Instant::now();
        let copy = threads.clone();
        let clone = t.elapsed();
        let t = std::time::Instant::now();
        db.save_threads(&copy).unwrap();
        let save = t.elapsed();
        let items: usize = threads.iter().map(|t| t.items.len()).sum();
        println!("threads {} items {items}: clone {clone:?}, unchanged save {save:?}", threads.len());
    }
}
