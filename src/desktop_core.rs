//! Authenticated local control of the background service. Only device_cli's
//! local listener dispatches here. Paired devices use the sync protocol.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::{
    hub::{Engine, HubEvent, PendingPrompt, Shared},
    live::{Patch, Reach},
    rt::{self, Cx, Signal},
    tasks::ScheduledTask,
    threads::{Store, Thread, UserMessage, Workspace},
};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

static CLIENT: AtomicBool = AtomicBool::new(false);
pub fn is_client() -> bool {
    CLIENT.load(Ordering::Acquire)
}

type Response = tokio::sync::oneshot::Sender<Result<Value>>;
static REQUESTS: OnceLock<tokio::sync::mpsc::UnboundedSender<(String, Value, Response)>> =
    OnceLock::new();
static INSTANCE: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
static CLOCK: LazyLock<tokio::sync::watch::Sender<u64>> =
    LazyLock::new(|| tokio::sync::watch::channel(1).0);
static EVENTS: Mutex<VecDeque<(u64, HubEvent)>> = Mutex::new(VecDeque::new());
static FLOOR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn changed(signal: Signal<HubEvent>) {
    CLOCK.send_modify(|rev| {
        *rev += 1;
        if let Signal::Emit(event) = signal {
            let mut events = EVENTS.lock().unwrap();
            events.push_back((*rev, event));
            if events.len() > 512 {
                FLOOR.store(events.pop_front().unwrap().0, Ordering::Release);
            }
        }
    });
}

pub fn start(engine: &rt::Model<Engine>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Value, Response)>();
    let _ = REQUESTS.set(tx);
    let engine = engine.clone();
    tokio::task::spawn_local(async move {
        let mut history = DesktopHistory::default();
        while let Some((method, params, reply)) = rx.recv().await {
            let result = engine.update(|engine, cx| match method.as_str() {
                "snapshot" => snapshot(&engine.shared().borrow(), &params, &mut history),
                "act" => act(engine, cx, serde_json::from_value(params)?),
                _ => bail!("unknown desktop method {method}"),
            });
            let _ = reply.send(result);
        }
    });
}

pub async fn request(method: &str, params: Value) -> Result<Value> {
    let sender = REQUESTS.get().context("CodeAny is starting")?;
    if method == "hello" {
        return Ok(
            json!({"version":env!("CARGO_PKG_VERSION"),"protocol":1,"pid":std::process::id(),"instance":*INSTANCE,"executable":std::env::current_exe().ok()}),
        );
    }
    if method == "snapshot" && params["wait"] == true && params["instance"] == **INSTANCE {
        let mut clock = CLOCK.subscribe();
        if params["since"].as_u64() == Some(*clock.borrow_and_update()) {
            let _ = tokio::time::timeout(Duration::from_secs(5), clock.changed()).await;
            if params["since"].as_u64() == Some(*clock.borrow()) {
                return Ok(Value::Null);
            }
        }
        // Coalesce adjacent deltas from streaming agents.
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let (reply, recv) = tokio::sync::oneshot::channel();
    sender
        .send((method.into(), params, reply))
        .map_err(|_| anyhow!("CodeAny is stopping"))?;
    recv.await?
}

#[derive(Serialize, Deserialize)]
pub enum Action {
    Save(Edits),
    Announce(HubEvent),
    Detect(Option<String>),
    RefreshHosts,
    Enqueue(u64, UserMessage),
    Dispatch(u64, bool),
    RemovePending(u64, String),
    RetryPending(u64, String),
    Stop(u64),
    Answer(u64, String, String),
    DeleteWorkspace(String),
    RemoveThread(u64, bool),
    SaveTask(ScheduledTask),
    DeleteTask(String),
    EnableTask(String, bool),
    RunTask(String),
    Read(u64),
}

fn act(e: &mut Engine, cx: &mut Cx<Engine>, action: Action) -> Result<Value> {
    match action {
        Action::Save(edits) => apply_edits(e, cx, edits)?,
        Action::Announce(event) => e.announce(event, cx),
        Action::Detect(machine) => e.detect_agents(machine, cx),
        Action::RefreshHosts => e.refresh_hosts(cx),
        Action::Enqueue(id, message) => {
            anyhow::ensure!(e.shared().borrow().thread(id).is_some(), "thread is gone");
            e.enqueue(id, message, cx);
            cx.emit(HubEvent::ThreadChanged(id));
        }
        Action::Dispatch(id, steer) => e.dispatch_prompt(id, steer, cx),
        Action::RemovePending(id, turn) => e.remove_pending_prompt(id, &turn, cx),
        Action::RetryPending(id, turn) => e.retry_pending_prompt(id, &turn, cx),
        Action::Stop(id) => e.stop(id, cx),
        Action::Answer(id, req, decision) => e.answer(id, req, &decision, cx),
        Action::DeleteWorkspace(id) => e.delete_workspace(&id, cx),
        Action::RemoveThread(id, propagate) => e.remove_thread(id, propagate, cx),
        Action::SaveTask(task) => e.save_task(task, cx),
        Action::DeleteTask(id) => e.delete_task(&id, cx),
        Action::EnableTask(id, enabled) => e.set_task_enabled(&id, enabled, cx),
        Action::RunTask(id) => e.run_task_now(&id, cx),
        Action::Read(id) => {
            e.shared().borrow_mut().unread.remove(&id);
        }
    }
    cx.notify();
    Ok(json!({"revision":*CLOCK.borrow(),"instance":*INSTANCE}))
}

#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    pub name: String,
    pub instance: String,
    pub revision: u64,
    pub reset: bool,
    pub events: Vec<HubEvent>,
    pub order: Vec<u64>,
    pub threads: Vec<Thread>,
    /// For a changed transcript, retain this many items from the requested revision.
    pub prefixes: HashMap<u64, usize>,
    pub prefs: Value,
    pub workspaces: Vec<Workspace>,
    pub tasks: Vec<ScheduledTask>,
    pub running: HashSet<u64>,
    pub pending: HashMap<u64, VecDeque<PendingPrompt>>,
    pub notes: HashMap<u64, String>,
    pub unread: HashSet<u64>,
    pub steer: HashSet<u64>,
    pub background: HashMap<u64, Vec<agl::protocol::BackgroundTask>>,
    pub seen_at: HashMap<u64, u64>,
    pub hosts: Vec<crate::remote::Device>,
    pub agents: Vec<(
        Option<String>,
        Result<Vec<agl::protocol::AgentInfo>, String>,
    )>,
    pub reach: HashMap<String, Reach>,
}

#[derive(Default)]
struct DesktopHistory {
    revision: u64,
    items: HashMap<u64, Vec<u64>>,
}

impl DesktopHistory {
    fn thread(&mut self, thread: &Thread, incremental: bool) -> (Thread, usize) {
        let hashes: Vec<_> = thread.items.iter().map(crate::live::item_hash).collect();
        let from = self
            .items
            .get(&thread.id)
            .filter(|_| incremental)
            .map_or(0, |old| {
                old.iter().zip(&hashes).take_while(|(a, b)| a == b).count()
            });
        self.items.insert(thread.id, hashes);
        let mut delta = thread.meta_clone();
        delta.items.extend_from_slice(&thread.items[from..]);
        (delta, from)
    }
}

fn snapshot(s: &Shared, params: &Value, history: &mut DesktopHistory) -> Result<Value> {
    let rev = *CLOCK.borrow();
    let since = params["since"].as_u64().unwrap_or(0);
    let reset = params["instance"] != **INSTANCE
        || since < FLOOR.load(Ordering::Acquire)
        || since > rev
        || since == 0;
    let events: Vec<_> = EVENTS
        .lock()
        .unwrap()
        .iter()
        .filter(|(r, _)| *r > since)
        .map(|(_, e)| e.clone())
        .collect();
    let full = reset
        || events
            .iter()
            .any(|e| matches!(e, HubEvent::WorkspacesChanged));
    let changed: HashSet<_> = events
        .iter()
        .filter_map(|e| match e {
            HubEvent::ThreadChanged(id) => Some(*id),
            _ => None,
        })
        .collect();
    let threads = &s.store.threads;
    let reach = s
        .store
        .workspaces
        .iter()
        .filter_map(|w| w.device.as_ref())
        .map(|m| (m.clone(), crate::live::reach(m)))
        .collect();
    let supports_deltas = params["deltas"] == true;
    let same_base = !reset && history.revision == since;
    let mut records = Vec::new();
    let mut prefixes = HashMap::new();
    if supports_deltas {
        let present: HashSet<_> = threads.iter().map(|t| t.id).collect();
        history.items.retain(|id, _| present.contains(id));
    }
    for thread in threads {
        if full
            || changed.contains(&thread.id)
            || (supports_deltas && !history.items.contains_key(&thread.id))
        {
            if supports_deltas {
                let (record, from) = history.thread(thread, same_base);
                if from != 0 {
                    prefixes.insert(thread.id, from);
                }
                records.push(record);
            } else {
                records.push(thread.clone());
            }
        }
    }
    if supports_deltas {
        history.revision = rev;
    }
    Ok(serde_json::to_value(Snapshot {
        name: crate::remote::cached_devices()
            .into_iter()
            .find(|d| d.is_self)
            .map(|d| d.name)
            .unwrap_or_else(crate::remote::this_name),
        instance: INSTANCE.clone(),
        revision: rev,
        reset,
        events,
        order: threads.iter().map(|t| t.id).collect(),
        threads: records,
        prefixes,
        prefs: preferences(&s.store),
        workspaces: s.store.workspaces.clone(),
        tasks: s.store.tasks.clone(),
        running: s.running.clone(),
        pending: s.pending_prompts.clone(),
        notes: s.notes.clone(),
        unread: s.unread.clone(),
        steer: s
            .running
            .iter()
            .filter(|id| s.can_steer(**id))
            .copied()
            .collect(),
        background: s.tasks.clone(),
        seen_at: s.tasks_seen_at.clone(),
        hosts: s.hosts.clone(),
        agents: s
            .agents_cache
            .iter()
            .map(|(m, a)| (m.clone(), a.clone()))
            .collect(),
        reach,
    })?)
}

// Only fields the UI edits travel back. A stale view can never replace
// transcripts, native session IDs, pending approvals, or scheduler records.
macro_rules! preference_fields {
    ($f:ident) => {
        $f!(
            agent,
            access,
            model,
            effort,
            favorites,
            projects,
            last_project,
            tab,
            theme,
            typography,
            machine,
            enabled_agents,
            agent_args,
            language,
            flat_project_threads,
            project_sort,
            tabs,
            remote_dirs,
            active_workspace,
            windows,
            workspace_themes
        )
    };
}
fn preferences(s: &Store) -> Value {
    macro_rules! get { ($($field:ident),*) => { json!({$(stringify!($field): &s.$field),*}) }; }
    preference_fields!(get)
}

pub fn set_preferences(s: &mut Store, values: &Value) -> Result<()> {
    macro_rules! set { ($($field:ident),*) => { $(if let Some(v) = values.get(stringify!($field)) {
        s.$field = serde_json::from_value(v.clone())?;
    })* }; }
    preference_fields!(set);
    Ok(())
}

#[derive(Default, Serialize, Deserialize)]
pub struct Edits {
    prefs: serde_json::Map<String, Value>,
    workspaces: HashMap<String, Value>,
    threads: HashMap<u64, Value>,
    new_threads: Vec<Thread>,
}

impl Edits {
    fn empty(&self) -> bool {
        self.prefs.is_empty()
            && self.workspaces.is_empty()
            && self.threads.is_empty()
            && self.new_threads.is_empty()
    }
}

fn apply_edits(e: &mut Engine, cx: &mut Cx<Engine>, edits: Edits) -> Result<()> {
    let shared = e.shared();
    let mut s = shared.borrow_mut();
    for t in &edits.new_threads {
        if let Some(existing) = s.thread(t.id) {
            anyhow::ensure!(
                t.creation_key.is_some() && existing.creation_key == t.creation_key,
                "thread ID {} is in use",
                t.id
            );
        }
    }
    // Decode the complete edit before changing anything. In particular, an
    // older desktop sending an incompatible field cannot leave half an edit.
    let prefs = Value::Object(edits.prefs);
    set_preferences(&mut Store::default(), &prefs)?;
    let mut workspaces = s.store.workspaces.clone();
    for (id, changes) in edits.workspaces {
        if let Some(ws) = workspaces.iter_mut().find(|w| w.id == id) {
            let mut value = serde_json::to_value(&*ws)?;
            value
                .as_object_mut()
                .unwrap()
                .extend(changes.as_object().context("invalid workspace")?.clone());
            *ws = serde_json::from_value(value)?;
        } else if changes.get("id").is_some() {
            let workspace: Workspace = serde_json::from_value(changes)?;
            anyhow::ensure!(workspace.id == id, "workspace ID mismatch");
            workspaces.push(workspace);
        }
    }
    let mut patches = Vec::new();
    for (id, delta) in edits.threads {
        let Some(thread) = s.thread(id) else { continue };
        let mut value = json!(Patch::of(thread));
        value
            .as_object_mut()
            .unwrap()
            .extend(delta.as_object().context("invalid thread")?.clone());
        let _: Patch = serde_json::from_value(value.clone())?;
        patches.push((id, value));
    }
    set_preferences(&mut s.store, &prefs)?;
    s.store.workspaces = workspaces;
    for t in edits.new_threads {
        if s.thread(t.id).is_some() {
            continue;
        }
        cx.emit(HubEvent::ThreadChanged(t.id));
        s.store.threads.insert(0, t);
    }
    drop(s);
    for (id, value) in patches {
        e.patch(id, &value, cx).map_err(|err| anyhow!(err))?;
    }
    shared.borrow().store.save();
    if prefs.get("language").is_some() {
        crate::i18n::apply(crate::i18n::preference_from_setting(
            shared.borrow().store.language.clone(),
        ));
    }
    Ok(())
}

#[cfg(feature = "app")]
pub(crate) mod client {
    use super::*;
    use std::cell::RefCell;
    #[derive(Default)]
    struct Baseline {
        prefs: Value,
        workspaces: HashMap<String, Value>,
        threads: HashMap<u64, Value>,
    }
    thread_local! {
        static BASE: RefCell<Baseline> = RefCell::default();
        static ACK: RefCell<(String,u64)> = RefCell::default();
        static REACH: RefCell<HashMap<String,Reach>> = RefCell::default();
    }
    fn fields(old: &Value, new: &Value) -> serde_json::Map<String, Value> {
        new.as_object()
            .into_iter()
            .flatten()
            .filter(|(k, v)| old.get(k) != Some(*v))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
    impl Baseline {
        fn of(s: &Store) -> Self {
            Self {
                prefs: preferences(s),
                workspaces: s
                    .workspaces
                    .iter()
                    .map(|w| (w.id.clone(), json!(w)))
                    .collect(),
                threads: s
                    .threads
                    .iter()
                    .map(|t| (t.id, json!(Patch::of(t))))
                    .collect(),
            }
        }
    }
    pub fn reset(s: &Store) {
        BASE.replace(Baseline::of(s));
    }
    pub fn save(s: &Store) -> Result<()> {
        anyhow::ensure!(
            BASE.with_borrow(|old| old.prefs.is_object()),
            "Waiting for the CodeAny service"
        );
        let next = Baseline::of(s);
        let edits = BASE.with_borrow(|old| {
            let mut changes = Edits {
                prefs: fields(&old.prefs, &next.prefs),
                ..Default::default()
            };
            for (id, w) in &next.workspaces {
                let mut delta = fields(old.workspaces.get(id).unwrap_or(&Value::Null), w);
                // Serde skips empty workspace maps and lists. Send their
                // empty values explicitly when the last entry was removed.
                if let Some(before) = old.workspaces.get(id).and_then(Value::as_object) {
                    for (key, previous) in before {
                        if w.get(key).is_none() {
                            delta.insert(
                                key.clone(),
                                if previous.is_object() {
                                    json!({})
                                } else {
                                    json!([])
                                },
                            );
                        }
                    }
                }
                if !delta.is_empty() {
                    changes.workspaces.insert(id.clone(), Value::Object(delta));
                }
            }
            for t in &s.threads {
                let Some(before) = old.threads.get(&t.id) else {
                    changes.new_threads.push(t.clone());
                    continue;
                };
                let mut delta = fields(before, &next.threads[&t.id]);
                if !delta.is_empty() {
                    if let Some(crate::threads::ChatItem::Handoff {
                        from_label,
                        to_label,
                        ..
                    }) = t.items.last()
                    {
                        delta.insert("from_label".into(), json!(from_label));
                        delta.insert("to_label".into(), json!(to_label));
                    }
                    changes.threads.insert(t.id, Value::Object(delta));
                }
            }
            changes
        });
        if !edits.empty() {
            action(Action::Save(edits))?;
            BASE.replace(next);
        }
        Ok(())
    }
    pub fn action(act: Action) -> Result<()> {
        let ack = crate::device_cli::desktop_call("act", serde_json::to_value(act)?)?;
        ACK.replace((
            ack["instance"]
                .as_str()
                .context("missing core instance")?
                .into(),
            ack["revision"].as_u64().context("missing core revision")?,
        ));
        Ok(())
    }
    pub fn current(s: &Snapshot) -> bool {
        ACK.with_borrow(|(instance, rev)| instance != &s.instance || *rev <= s.revision)
    }
    pub fn set_reach(map: HashMap<String, Reach>) {
        REACH.replace(map);
    }
    pub fn reach(machine: &str) -> Reach {
        REACH.with_borrow(|m| m.get(machine).copied().unwrap_or(Reach::Unavailable))
    }
}

#[cfg(feature = "app")]
pub fn attach() -> Result<()> {
    use std::{process::Stdio, time::Instant};
    CLIENT.store(true, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut started = false;
    let mut child: Option<std::process::Child> = None;
    loop {
        if let Some(process) = child.as_mut()
            && let Some(status) = process.try_wait()?
        {
            bail!(
                "CodeAny service exited with {status}. See {}",
                crate::paths::home().join("serve.log").display()
            );
        }
        if let Ok(info) = crate::device_cli::desktop_call("hello", Value::Null) {
            let version = info["version"]
                .as_str()
                .context("missing service version")?;
            let numbers = |v: &str| {
                v.split(['.', '-'])
                    .take(3)
                    .map(str::parse::<u64>)
                    .collect::<Result<Vec<_>, _>>()
            };
            let current = env!("CARGO_PKG_VERSION");
            let newer_service = numbers(version)? > numbers(current)?;
            if (version == current || newer_service) && info["protocol"] == 1 {
                if let Some(mut child) = child.take() {
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                }
                return Ok(());
            }
            if newer_service {
                bail!("The running CodeAny service is newer. Update the desktop to {version}.");
            }
            if !started {
                crate::device_cli::stop_core()?;
            }
        }
        if !started && let Ok(lock) = crate::serve::lock() {
            drop(lock);
            match crate::service::start_for_desktop() {
                Ok(true) => {
                    started = true;
                    continue;
                }
                Ok(false) => {}
                Err(err) => eprintln!(
                    "codeany: could not start the login service: {err:#}; starting CodeAny directly"
                ),
            }
            let log = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(crate::paths::home().join("serve.log"))?;
            let exe = std::env::current_exe()?;
            child = Some(
                crate::command(exe)
                    .arg("serve")
                    .stdin(Stdio::null())
                    .stdout(log.try_clone()?)
                    .stderr(log)
                    .spawn()?,
            );
            started = true;
        }
        if Instant::now() >= deadline {
            bail!(
                "could not connect to the CodeAny background service in {}",
                crate::paths::home().display()
            );
        }
        std::thread::sleep(Duration::from_millis(75));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::threads::ChatItem;

    #[test]
    fn transcript_delta_keeps_only_the_matching_prefix() {
        let mut thread = Thread::new(None, "codex".into(), "ask".into());
        thread.items = vec![
            ChatItem::User("question".into()),
            ChatItem::Assistant("first".into()),
        ];
        let mut history = DesktopHistory::default();
        let (initial, prefix) = history.thread(&thread, false);
        assert_eq!((prefix, initial.items.len()), (0, 2));
        // Equal-length text replacements and appended streaming text both count.
        thread.items[1] = ChatItem::Assistant("later".into());
        let (delta, prefix) = history.thread(&thread, true);
        assert_eq!(prefix, 1);
        assert!(matches!(&delta.items[..], [ChatItem::Assistant(s)] if s == "later"));
        let (again, prefix) = history.thread(&thread, false);
        assert_eq!((prefix, again.items.len()), (0, 2));
    }

    #[test]
    fn desktop_preferences_leave_transcripts_and_tasks_with_the_owner() {
        let mut store = Store::default();
        let t = Thread::new(None, "codex".into(), "ask".into());
        store.threads.push(t);
        set_preferences(
            &mut store,
            &json!({"theme":"daylight","threads":[],"tasks":[]}),
        )
        .unwrap();
        assert_eq!(store.theme.as_deref(), Some("daylight"));
        assert_eq!(store.threads.len(), 1);
        let fields = preferences(&store);
        assert!(fields.get("threads").is_none());
        assert!(fields.get("tasks").is_none());
    }
}
