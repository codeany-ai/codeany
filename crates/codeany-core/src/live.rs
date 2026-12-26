//! One record of each thread, the same on every device.
//!
//! A thread belongs to the device its agent runs on, and only that device
//! writes it: its transcript, its queue of messages, whether a turn is under
//! way. Every other device (another computer, a phone) shows that record and
//! asks the owner to act on it (send a message, stop, answer an approval,
//! rename, archive) instead of driving the agent itself and writing back a
//! copy. So whichever device you look from, a thread reads the same.
//!
//! On the `codeany` service, besides what [`crate::sync`] serves:
//!
//! - `threads.changes {epoch, cursor}`: waits (up to [`WAIT`]) until something
//!   changes after `cursor`, then answers what did: each thread's meta,
//!   live state, and its items from the first one that changed. A cursor
//!   from another run of CodeAny (`epoch`), or one too old, gets `reset`:
//!   every thread's size and hash, to fetch those that differ.
//! - `threads.fetch {id}`: one thread in full, as an update from item 0.
//! - `threads.prompt {thread, turn_id, message}`: queue a message (making
//!   the thread first if the owner does not have it yet).
//! - `threads.dispatch {id, steer}`, `threads.unqueue {id, turn_id}`,
//!   `threads.retry {id, turn_id}`, `threads.stop {id}`,
//!   `threads.answer {id, request_id, decision}`, `threads.patch {id, ..}`.
//!
//! An owner too old to know `threads.changes` is mirrored as before
//! ([`crate::sync`]'s polling and writing back).

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    agl_bridge,
    threads::{ChatItem, Thread, UserMessage},
};

/// How long a `threads.changes` waits for something to change.
const WAIT: Duration = Duration::from_secs(20);
/// Target maximum serialized payload size for one `threads.fetch` chunk.
/// Kept well below common relay WebSocket frame limits (e.g. 1 MiB).
pub(crate) const FETCH_CHUNK_BYTES: usize = 256 * 1024;
/// How many remote transcript fetches may run at once so one burst never
/// saturates a connection.
const MAX_CONCURRENT_FETCHES: usize = 2;
/// Retry attempts for a remote transcript fetch before reporting failure.
const MAX_FETCH_ATTEMPTS: u32 = 5;
/// Changes remembered per thread, to send only the items that changed.
const KEPT_CHANGES: usize = 64;
/// Deletions remembered, to tell devices that were away.
const KEPT_DELETES: usize = 256;
/// Turns that ended, kept per thread for the devices that sent them.
pub const KEPT_ENDS: usize = 8;

// ---- What travels ------------------------------------------------------------

/// What a thread's owner is doing with it right now.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Live {
    #[serde(default)]
    pub running: bool,
    /// A note on the "Working…" line: retries, stalls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Whether a message can be put into the running turn.
    #[serde(default)]
    pub steer: bool,
    /// Messages waiting for the agent, the first one next.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<Pending>,
    /// The turns that ended last, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ended: Vec<Ended>,
    /// What its agent runs in the background, as it last said.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<agl::protocol::BackgroundTask>,
    /// For a bot's active member/topic thread: `(turn_id, start_item_index)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_turn: Option<(String, usize)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub turn_id: String,
    pub message: UserMessage,
    /// `waiting`, `sending`, `accepted`, `queued` or `failed`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ended {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items_end: Option<usize>,
    pub turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One thread as it changed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Update {
    pub id: u64,
    #[serde(default)]
    pub deleted: bool,
    /// The thread without its items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Thread>,
    /// `items` replace everything from this index on.
    #[serde(default)]
    pub from: usize,
    #[serde(default)]
    pub items: Vec<ChatItem>,
    /// How many items the thread has, and their hash: to check the copy.
    #[serde(default)]
    pub len: usize,
    #[serde(default)]
    pub content: u64,
    #[serde(default)]
    pub live: Live,
    /// Set by chunked `threads.fetch` when more items follow `from + items.len()`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
}

/// A thread's size and hash, in a reset.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Listed {
    pub id: u64,
    pub len: usize,
    pub content: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Changes {
    epoch: String,
    cursor: u64,
    #[serde(default)]
    reset: bool,
    /// With `reset`: every thread there is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    listed: Vec<Listed>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    updates: Vec<Update>,
}

/// The fields another device may change on a thread it does not own.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Patch {
    pub title: String,
    pub workspace: Option<String>,
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub access: String,
    pub settled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_machine_name: Option<String>,
}

impl Patch {
    pub fn of(thread: &Thread) -> Self {
        Self {
            title: thread.title.clone(),
            workspace: thread.workspace.clone(),
            agent: thread.agent.clone(),
            model: thread.model.clone(),
            effort: thread.effort.clone(),
            access: thread.access.clone(),
            settled: thread.settled,
            agent_machine: thread.agent_machine.clone(),
            agent_machine_name: thread.agent_machine_name.clone(),
        }
    }
}

// ---- The owner's side -------------------------------------------------------

struct Entry {
    thread: Arc<Thread>,
    /// Each item's hash, to find the first that changed.
    hashes: Vec<u64>,
    /// Each item's serialized byte size, for chunked `threads.fetch`.
    sizes: Vec<usize>,
    meta: String,
    live: Live,
    /// What last changed cheaply: (updated_at, items, last item's weight).
    quick: (u64, usize, usize),
    content: u64,
    seq: u64,
    /// (seq, first item that changed then), oldest first.
    changes: VecDeque<(u64, usize)>,
}

struct Feed {
    epoch: String,
    seq: u64,
    entries: HashMap<u64, Entry>,
    /// (seq, id) of threads deleted, oldest first.
    deleted: VecDeque<(u64, u64)>,
    /// Nothing before this seq is known any more.
    floor: u64,
}

static FEED: LazyLock<Mutex<Feed>> = LazyLock::new(|| {
    Mutex::new(Feed {
        epoch: uuid::Uuid::new_v4().simple().to_string(),
        seq: 0,
        entries: HashMap::new(),
        deleted: VecDeque::new(),
        floor: 0,
    })
});
static WAKE: LazyLock<tokio::sync::watch::Sender<u64>> = LazyLock::new(|| tokio::sync::watch::channel(0).0);

fn hash_text(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn item_hash_and_size(item: &ChatItem) -> (u64, usize) {
    let encoded = serde_json::to_string(item).unwrap_or_default();
    (hash_text(&encoded), encoded.len())
}

pub(crate) fn item_hash(item: &ChatItem) -> u64 {
    item_hash_and_size(item).0
}

/// Whether a thread of this device is worth telling others about: one
/// with a transcript, a bot/group chat, or a message on its way to one.
fn shown(thread: &Thread, live: Option<&Live>) -> bool {
    !thread.items.is_empty()
        || thread.group.is_some()
        || live.is_some_and(|l| l.running || !l.pending.is_empty())
}

/// The threads that run here as they are now, with what their agents are
/// doing (`None`: as last published). Threads missing from `threads` were
/// deleted. Call after every change; unchanged threads cost little.
pub fn publish<'a>(threads: impl Iterator<Item = (&'a Thread, Option<Live>)>) {
    let mut feed = FEED.lock().unwrap();
    let start = feed.seq;
    let mut present = HashSet::new();
    for (thread, live) in threads {
        if thread.machine.is_some() {
            continue;
        }
        let live = live.or_else(|| feed.entries.get(&thread.id).map(|e| e.live.clone())).unwrap_or_default();
        if !shown(thread, Some(&live)) {
            continue;
        }
        present.insert(thread.id);
        let quick = (
            thread.updated_at,
            thread.items.len(),
            thread.items.last().map(crate::threads::item_weight).unwrap_or(0),
        );
        let meta = serde_json::to_string(&thread.meta_clone()).unwrap_or_default();
        let entry = feed.entries.get(&thread.id);
        let items_changed = entry.is_none_or(|e| e.quick != quick);
        let meta_changed = entry.is_none_or(|e| e.meta != meta);
        let live_changed = entry.is_none_or(|e| e.live != live);
        if !items_changed && !meta_changed && !live_changed {
            continue;
        }
        let (hashes, sizes, from) = if items_changed {
            let mut hashes = Vec::with_capacity(thread.items.len());
            let mut sizes = Vec::with_capacity(thread.items.len());
            for item in &thread.items {
                let (h, sz) = item_hash_and_size(item);
                hashes.push(h);
                sizes.push(sz);
            }
            let old = entry.map(|e| e.hashes.as_slice()).unwrap_or(&[]);
            let same = old.iter().zip(&hashes).take_while(|(a, b)| a == b).count();
            let from = if same == old.len() && same == hashes.len() { hashes.len() } else { same };
            (hashes, sizes, from)
        } else {
            let e = entry.unwrap();
            (e.hashes.clone(), e.sizes.clone(), e.hashes.len())
        };
        let content = if items_changed { crate::sync::content_hash(&thread.items) } else { entry.unwrap().content };
        let snapshot = if items_changed || meta_changed { Arc::new(thread.clone()) } else { entry.unwrap().thread.clone() };
        feed.seq += 1;
        let seq = feed.seq;
        let mut changes = feed.entries.remove(&thread.id).map(|e| e.changes).unwrap_or_default();
        changes.push_back((seq, from));
        while changes.len() > KEPT_CHANGES {
            changes.pop_front();
        }
        feed.entries.insert(
            thread.id,
            Entry { thread: snapshot, hashes, sizes, meta, live, quick, content, seq, changes },
        );
    }
    let gone: Vec<u64> = feed.entries.keys().filter(|id| !present.contains(id)).copied().collect();
    for id in gone {
        feed.entries.remove(&id);
        feed.seq += 1;
        let seq = feed.seq;
        feed.deleted.push_back((seq, id));
        while feed.deleted.len() > KEPT_DELETES {
            if let Some((seq, _)) = feed.deleted.pop_front() {
                feed.floor = feed.floor.max(seq);
            }
        }
    }
    if feed.seq != start {
        let seq = feed.seq;
        drop(feed);
        WAKE.send_replace(seq);
    }
}

/// Only meta changed (a save): publish it with the live state as it was.
pub fn publish_saved(threads: &[Thread]) {
    publish(threads.iter().map(|t| (t, None)));
}

fn fetch_slice(entry: &Entry, from: usize, max_bytes: Option<usize>) -> Update {
    let total = entry.thread.items.len();
    let start = from.min(total);
    let end = match max_bytes.filter(|b| *b > 0) {
        Some(budget) if start < total => {
            let mut used = 0usize;
            let mut end = start;
            while end < total {
                let sz = entry.sizes.get(end).copied().unwrap_or(0);
                // Always send at least one item so a single oversized item still progresses.
                if end > start && used.saturating_add(sz) > budget {
                    break;
                }
                used = used.saturating_add(sz);
                end += 1;
            }
            end
        }
        _ => total,
    };
    Update {
        id: entry.thread.id,
        deleted: false,
        meta: (start == 0).then(|| entry.thread.meta_clone()),
        from: start,
        items: entry.thread.items[start..end].to_vec(),
        len: total,
        content: entry.content,
        live: entry.live.clone(),
        more: end < total,
    }
}

fn update_of(entry: &Entry, from: usize) -> Update {
    let from = from.min(entry.thread.items.len());
    Update {
        id: entry.thread.id,
        deleted: false,
        meta: Some(entry.thread.meta_clone()),
        from,
        items: entry.thread.items[from..].to_vec(),
        len: entry.thread.items.len(),
        content: entry.content,
        live: entry.live.clone(),
        more: false,
    }
}

/// `threads.changes`.
async fn changes(params: Value) -> Result<Value> {
    let epoch = params["epoch"].as_str().unwrap_or_default().to_string();
    let cursor = params["cursor"].as_u64().unwrap_or(0);
    let mut wake = WAKE.subscribe();
    let current = FEED.lock().unwrap().epoch.clone();
    if epoch == current && cursor > 0 {
        let _ = tokio::time::timeout(WAIT, wake.wait_for(|seq| *seq > cursor)).await;
    }
    let feed = FEED.lock().unwrap();
    let mut out = Changes { epoch: feed.epoch.clone(), cursor: feed.seq, ..Default::default() };
    if epoch != feed.epoch || cursor == 0 || cursor < feed.floor || cursor > feed.seq {
        out.reset = true;
        out.listed = feed
            .entries
            .values()
            .map(|e| Listed { id: e.thread.id, len: e.thread.items.len(), content: e.content })
            .collect();
        // Meta and live state are small: they come along, items are fetched.
        out.updates = feed.entries.values().map(|e| update_of(e, e.thread.items.len())).collect();
        return Ok(serde_json::to_value(out)?);
    }
    for entry in feed.entries.values().filter(|e| e.seq > cursor) {
        // Changes older than the ones kept: everything.
        let known = entry.changes.front().is_some_and(|(seq, _)| *seq <= cursor + 1);
        let from = if known {
            entry.changes.iter().filter(|(seq, _)| *seq > cursor).map(|(_, from)| *from).min().unwrap_or(0)
        } else {
            0
        };
        out.updates.push(update_of(entry, from));
    }
    for (_, id) in feed.deleted.iter().filter(|(seq, _)| *seq > cursor) {
        if !feed.entries.contains_key(id) {
            out.updates.push(Update {
                id: *id,
                deleted: true,
                meta: None,
                from: 0,
                items: Vec::new(),
                len: 0,
                content: 0,
                live: Live::default(),
                more: false,
            });
        }
    }
    Ok(serde_json::to_value(out)?)
}

/// Whether `method` is one of these, served by [`serve`].
pub fn serves(method: &str) -> bool {
    matches!(
        method,
        "threads.changes"
            | "ssh.import"
            | "workspaces.add_project"
            | "threads.fetch"
            | "threads.prompt"
            | "threads.dispatch"
            | "threads.unqueue"
            | "threads.retry"
            | "threads.stop"
            | "threads.answer"
            | "threads.answer_question"
            | "threads.patch"
            | "bots.create"
            | "bots.edit_profile"
            | "bots.import_cloud"
            | "bots.sync_grok_bot"
            | "bots.delete_grok_bot"
            | "bots.delete"
            | "bots.chat"
            | "bots.send"
            | "bots.stop"
            | "bots.peer_message"
            | "bots.record_peer_exchange"
            | "agents.args_get"
            | "agents.args_set"
            | "groups.save"
            | "groups.current"
            | "tasks.list"
            | "tasks.create"
            | "tasks.update"
            | "tasks.delete"
            | "tasks.run"
    )
}

/// One request of another device.
pub async fn serve(method: String, params: Value) -> Result<Value> {
    match method.as_str() {
        "threads.changes" => changes(params).await,
        "threads.fetch" => {
            let id = params["id"].as_u64().ok_or_else(|| anyhow!("id is required"))?;
            let from = params["from"].as_u64().unwrap_or(0) as usize;
            let max_bytes = params["max_bytes"].as_u64().map(|n| n as usize);
            let feed = FEED.lock().unwrap();
            Ok(match feed.entries.get(&id) {
                Some(entry) => serde_json::to_value(fetch_slice(entry, from, max_bytes))?,
                None => Value::Null,
            })
        }
        // What only the window can do: it carries the request out.
        _ => {
            let (reply, answer) = futures::channel::oneshot::channel();
            if !crate::sync::send_command(method, params, reply) {
                return Err(anyhow!("CodeAny is not ready on that device"));
            }
            answer.await.map_err(|_| anyhow!("CodeAny closed"))?.map_err(|err| anyhow!(err))
        }
    }
}

// ---- Other devices' threads --------------------------------------------------

#[derive(Default)]
struct Following {
    /// Owners that keep the record (answer `threads.changes`).
    live: HashSet<String>,
    /// Owners whose changes are being followed now.
    running: HashSet<String>,
    /// Owners too old to keep the record: shown as needing an update.
    outdated: HashSet<String>,
    /// Remote transcripts currently being fetched, to avoid duplicate RPCs.
    fetching: HashSet<(String, u64)>,
    /// What each owner's threads last said about the fields this device may
    /// change: a change here differs from it and is sent.
    known: HashMap<(String, u64), Patch>,
    /// Changes not yet taken by their owner.
    patches: HashMap<(String, u64), Value>,
}

static FOLLOWING: LazyLock<Mutex<Following>> = LazyLock::new(|| Mutex::new(Following::default()));
static FETCH_LIMIT: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(MAX_CONCURRENT_FETCHES));

/// How another device's workspaces can be shown now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reach {
    /// Followed: its threads here are as it has them.
    Connected,
    /// Reachable, its threads not in yet.
    Connecting,
    /// Its CodeAny is too old to be followed.
    Outdated,
    /// Out of reach.
    Unavailable,
}

/// How `machine`'s workspaces can be shown now.
pub fn reach(machine: &str) -> Reach {
    let state = FOLLOWING.lock().unwrap();
    if state.live.contains(machine) {
        Reach::Connected
    } else if state.outdated.contains(machine) {
        Reach::Outdated
    } else if state.running.contains(machine) || reachable(machine) {
        Reach::Connecting
    } else {
        Reach::Unavailable
    }
}

/// What arrives from an owner, for the hub to apply.
pub enum Arrived {
    Update { machine: String, update: Box<Update> },
    /// Every thread `machine` has (after a reset).
    Listed { machine: String, listed: Vec<Listed> },
    /// Fetching a remote thread's transcript failed after retries.
    FetchFailed { machine: String, id: u64, error: String },
    /// `machine` is out of reach: nothing of it runs as far as this device
    /// can tell, until it says so again.
    Away { machine: String },
}

/// Follow `machine`'s threads while it is reachable. Cheap to call again.
pub fn follow(machine: String) {
    {
        let mut state = FOLLOWING.lock().unwrap();
        if !state.running.insert(machine.clone()) {
            return;
        }
    }
    agl_bridge::runtime().spawn(async move {
        run(&machine).await;
        {
            let mut state = FOLLOWING.lock().unwrap();
            state.running.remove(&machine);
            state.live.remove(&machine);
        }
        crate::sync::arrived(Arrived::Away { machine });
    });
}

fn reachable(machine: &str) -> bool {
    let devices = crate::remote::cached_devices();
    // If this paired device is now addressed under another route id (e.g.
    // `dev_…` instead of `peer:…`), stop following the superseded route even
    // while its old socket has not timed out yet.
    if devices
        .iter()
        .any(|d| d.id != machine && !d.is_self && crate::peer::same_device(&d.id, machine))
    {
        return false;
    }
    devices.iter().any(|d| d.id == machine && !d.is_self && d.usable())
        || agl_bridge::is_connected(machine)
        || crate::ssh::server_of(machine).is_some_and(|s| s.core)
}

async fn run(machine: &str) {
    let backend = agl_bridge::backend_for(Some(machine), crate::sync::SERVICE);
    let mut epoch = String::new();
    let mut cursor = 0u64;
    let mut failures = 0u32;
    loop {
        if !reachable(machine) {
            return;
        }
        flush_patches(machine).await;
        let reply = backend.call("threads.changes", json!({ "epoch": epoch, "cursor": cursor })).await;
        let changes = match reply.and_then(|v| Ok(serde_json::from_value::<Changes>(v)?)) {
            Ok(changes) => changes,
            Err(err) => {
                if format!("{err:#}").contains("unknown method") {
                    // An older CodeAny: nothing of it shows until it is updated.
                    {
                        let mut state = FOLLOWING.lock().unwrap();
                        state.live.remove(machine);
                        state.outdated.insert(machine.to_string());
                    }
                    crate::sync::arrived(Arrived::Away { machine: machine.to_string() });
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    return;
                }
                // An SSH host remains configured while it is offline. Drop
                // its displayed records on error.
                if crate::ssh::is_ssh(machine) {
                    if FOLLOWING.lock().unwrap().live.remove(machine) {
                        crate::sync::arrived(Arrived::Away { machine: machine.to_string() });
                    }
                }
                // Reconcile metadata on reconnect: a reset carries only
                // metadata + live state (not transcripts), so re-syncing from
                // cursor 0 is cheap and recovers any thread missed across drops.
                epoch.clear();
                cursor = 0;
                failures += 1;
                tokio::time::sleep(Duration::from_secs(u64::from(failures.min(10)))).await;
                continue;
            }
        };
        failures = 0;
        {
            let mut state = FOLLOWING.lock().unwrap();
            state.outdated.remove(machine);
            state.live.insert(machine.to_string());
        }
        let reset = changes.reset;
        epoch = changes.epoch;
        cursor = changes.cursor;
        for update in changes.updates {
            crate::sync::arrived(Arrived::Update { machine: machine.to_string(), update: Box::new(update) });
        }
        if reset {
            crate::sync::arrived(Arrived::Listed { machine: machine.to_string(), listed: changes.listed });
        }
    }
}

/// Fetch a full thread transcript in byte-capped chunks, remaining compatible
/// with older servers that ignore `from`/`max_bytes` and return the full thread.
async fn fetch_all_chunks<F, Fut>(id: u64, max_bytes: usize, mut fetch_chunk: F) -> Result<Option<Update>>
where
    F: FnMut(usize, usize) -> Fut,
    Fut: std::future::Future<Output = Result<Option<Update>>>,
{
    let mut from = 0usize;
    let mut meta: Option<Thread> = None;
    let mut items: Vec<ChatItem> = Vec::new();
    loop {
        let Some(chunk) = fetch_chunk(from, max_bytes).await? else {
            return Ok(None);
        };
        if chunk.from == 0 {
            if let Some(m) = chunk.meta {
                meta = Some(m);
            }
            items = chunk.items;
        } else if chunk.from == items.len() {
            if meta.is_none() {
                meta = chunk.meta;
            }
            items.extend(chunk.items);
        } else {
            anyhow::bail!("unexpected chunk offset {} (expected {}) for thread {id}", chunk.from, items.len());
        }
        let live = chunk.live;
        let done = !chunk.more || items.len() >= chunk.len;
        if done {
            if items.len() != chunk.len {
                anyhow::bail!(
                    "transcript length changed during fetch for thread {id} (got {}, expected {})",
                    items.len(),
                    chunk.len
                );
            }
            if chunk.len > 0 && crate::sync::content_hash(&items) != chunk.content.max(1) {
                anyhow::bail!("transcript content changed during fetch for thread {id}");
            }
            return Ok(Some(Update {
                id,
                deleted: false,
                meta,
                from: 0,
                items,
                len: chunk.len,
                content: chunk.content,
                live,
                more: false,
            }));
        }
        if items.len() == from {
            anyhow::bail!("chunked fetch made no progress at item {from} for thread {id}");
        }
        from = items.len();
    }
}

struct FetchGuard {
    key: (String, u64),
}

impl Drop for FetchGuard {
    fn drop(&mut self) {
        FOLLOWING.lock().unwrap().fetching.remove(&self.key);
    }
}

/// Fetch thread `id` from `machine` in byte-capped chunks with deduplication,
/// bounded concurrency, and retry with backoff.
pub fn refetch(machine: String, id: u64) {
    let key = (machine.clone(), id);
    if !FOLLOWING.lock().unwrap().fetching.insert(key.clone()) {
        return;
    }
    agl_bridge::runtime().spawn(async move {
        let _guard = FetchGuard { key };
        let Ok(_permit) = FETCH_LIMIT.acquire().await else {
            return;
        };
        let backend = agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE);
        for attempt in 1..=MAX_FETCH_ATTEMPTS {
            if !reachable(&machine) {
                crate::sync::arrived(Arrived::FetchFailed {
                    machine,
                    id,
                    error: "device is offline".into(),
                });
                return;
            }
            let result = fetch_all_chunks(id, FETCH_CHUNK_BYTES, |from, max_bytes| {
                let backend = backend.clone();
                async move {
                    let value = backend
                        .call(
                            "threads.fetch",
                            json!({ "id": id, "from": from, "max_bytes": max_bytes }),
                        )
                        .await?;
                    if value.is_null() {
                        return Ok(None);
                    }
                    Ok(serde_json::from_value::<Option<Update>>(value)?)
                }
            })
            .await;
            match result {
                Ok(Some(update)) => {
                    crate::sync::arrived(Arrived::Update {
                        machine,
                        update: Box::new(update),
                    });
                    return;
                }
                Ok(None) => {
                    crate::sync::arrived(Arrived::Update {
                        machine,
                        update: Box::new(Update {
                            id,
                            deleted: true,
                            meta: None,
                            from: 0,
                            items: Vec::new(),
                            len: 0,
                            content: 0,
                            live: Live::default(),
                            more: false,
                        }),
                    });
                    return;
                }
                Err(err) => {
                    let message = format!("{err:#}");
                    eprintln!(
                        "codeany: fetch thread {id} from {machine} failed (attempt {attempt}/{MAX_FETCH_ATTEMPTS}): {message}"
                    );
                    if attempt < MAX_FETCH_ATTEMPTS && reachable(&machine) {
                        let delay = 1u64 << (attempt - 1).min(3);
                        tokio::time::sleep(Duration::from_secs(delay)).await;
                    } else {
                        crate::sync::arrived(Arrived::FetchFailed {
                            machine,
                            id,
                            error: message,
                        });
                        return;
                    }
                }
            }
        }
    });
}

/// The hub applied what `machine` said about thread `id`.
pub fn applied(machine: &str, thread: &Thread) {
    FOLLOWING.lock().unwrap().known.insert((machine.to_string(), thread.id), Patch::of(thread));
}

/// The hub dropped thread `id` of `machine`.
pub fn forget(machine: &str, id: u64) {
    let mut state = FOLLOWING.lock().unwrap();
    let key = (machine.to_string(), id);
    state.known.remove(&key);
    state.patches.remove(&key);
}

/// The hub moved thread `id` from superseded route `from` to `to`.
pub fn migrate(from: &str, to: &str, id: u64) {
    if from == to {
        return;
    }
    let mut state = FOLLOWING.lock().unwrap();
    let old_key = (from.to_string(), id);
    let new_key = (to.to_string(), id);
    if let Some(known) = state.known.remove(&old_key) {
        state.known.entry(new_key.clone()).or_insert(known);
    }
    if let Some(patch) = state.patches.remove(&old_key) {
        state.patches.entry(new_key).or_insert(patch);
    }
}

/// Saved here: what changed on a thread `machine` owns goes to it.
pub fn saved(machine: &str, thread: &Thread) {
    let key = (machine.to_string(), thread.id);
    let mut state = FOLLOWING.lock().unwrap();
    // Not on its owner yet: it goes along with its first message.
    let Some(known) = state.known.get(&key) else { return };
    let now = Patch::of(thread);
    if *known == now {
        return;
    }
    let mut patch = serde_json::to_value(&now).unwrap_or(Value::Null);
    patch["id"] = json!(thread.id);
    // A switch of agent, model, or runner device is marked in the transcript as here.
    if (known.agent != now.agent || known.model != now.model || known.agent_machine != now.agent_machine)
        && let Some(ChatItem::Handoff { from_label, to_label, .. }) = thread.items.last()
    {
        patch["from_label"] = json!(from_label);
        patch["to_label"] = json!(to_label);
    }
    state.known.insert(key.clone(), now);
    state.patches.insert(key, patch);
    drop(state);
    let machine = machine.to_string();
    agl_bridge::runtime().spawn(async move { flush_patches(&machine).await });
}

pub(crate) async fn flush_patches(machine: &str) {
    let patches: Vec<((String, u64), Value)> = {
        let state = FOLLOWING.lock().unwrap();
        state.patches.iter().filter(|((m, _), _)| m == machine).map(|(k, v)| (k.clone(), v.clone())).collect()
    };
    let backend = agl_bridge::backend_for(Some(machine), crate::sync::SERVICE);
    for (key, patch) in patches {
        if backend.call("threads.patch", patch.clone()).await.is_ok() {
            let mut state = FOLLOWING.lock().unwrap();
            if state.patches.get(&key) == Some(&patch) {
                state.patches.remove(&key);
            }
        }
    }
}

/// Ask `machine` to carry out `method` on one of its threads.
pub async fn ask(machine: String, method: &'static str, params: Value) -> Result<Value, String> {
    agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE)
        .call(method, params)
        .await
        .map_err(|err| format!("{err:#}"))
}

/// Store saves also publish to this process-wide feed. Keep tests with
/// independent stores from invalidating another test's live cursor.
#[cfg(test)]
pub(crate) fn lock_test_feed() -> std::sync::MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: u64, items: &[&str]) -> Thread {
        let mut t = Thread::new(None, "claude".into(), "full".into());
        t.id = id;
        t.items = items.iter().map(|s| ChatItem::Assistant((*s).into())).collect();
        t
    }

    fn take(cursor: u64) -> Changes {
        let epoch = FEED.lock().unwrap().epoch.clone();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let value = rt.block_on(changes(json!({ "epoch": epoch, "cursor": cursor }))).unwrap();
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn bot_chats_and_their_members_publish_to_the_remote_feed() {
        let _turn = lock_test_feed();
        let ordinary = thread(9_000_041, &["shared"]);
        let mut group = thread(9_000_042, &[]);
        group.group = Some(crate::bots::Chat::default());
        let mut member = thread(9_000_043, &["local member"]);
        member.member_of = Some(group.id);
        let mut bot_chat = thread(9_000_044, &[]);
        bot_chat.bot = Some("bot-test".into());
        bot_chat.group = Some(crate::bots::Chat::default());
        publish_saved(&[ordinary.clone(), group.clone(), member.clone(), bot_chat.clone()]);
        let feed = FEED.lock().unwrap();
        assert!(feed.entries.contains_key(&ordinary.id));
        assert!(feed.entries.contains_key(&group.id));
        assert!(feed.entries.contains_key(&member.id));
        assert!(feed.entries.contains_key(&bot_chat.id));
    }

    #[test]
    fn only_what_changed_travels() {
        let _turn = lock_test_feed();
        let id = 9_000_001;
        let mut t = thread(id, &["a", "b"]);
        publish(std::iter::once((&t, Some(Live::default()))));
        let cursor = FEED.lock().unwrap().seq;

        // A reply grows in place: only the last item is sent.
        t.items[1] = ChatItem::Assistant("bc".into());
        t.updated_at += 1;
        publish(std::iter::once((&t, Some(Live { running: true, ..Default::default() }))));
        let changes = take(cursor);
        let update = changes.updates.iter().find(|u| u.id == id).unwrap();
        assert_eq!(update.from, 1);
        assert_eq!(update.items.len(), 1);
        assert_eq!(update.len, 2);
        assert!(update.live.running);

        // Applied to a copy, it is the record.
        let mut copy = thread(id, &["a", "b"]);
        copy.items.truncate(update.from);
        copy.items.extend(update.items.clone());
        assert_eq!(crate::sync::content_hash(&copy.items), update.content);

        // Deleted: said so.
        let cursor = changes.cursor;
        publish(std::iter::empty());
        let changes = take(cursor);
        assert!(changes.updates.iter().any(|u| u.id == id && u.deleted));
    }

    /// Over the real service: a request waiting for changes holds up no
    /// other, a change wakes it, and a command reaches the window.
    #[test]
    fn the_service_answers_while_a_device_waits() {
        use futures::{SinkExt as _, StreamExt as _};
        let _turn = lock_test_feed();
        let mut inbox = crate::sync::start(&[]);
        let rt = agl_bridge::runtime();
        rt.block_on(async {
            let url = crate::sync::server_url().await.unwrap();
            let (ws, _) = tokio_tungstenite::connect_async(url).await.unwrap();
            let (mut tx, mut rx) = ws.split();
            let mut ask = async |id: &str, method: &str, params: Value| {
                let msg = agl::protocol::WireMsg::Request { id: id.into(), method: method.into(), params }.to_json();
                tx.send(tokio_tungstenite::tungstenite::Message::Text(msg.into())).await.unwrap();
            };
            let mut next = async || -> (String, Value) {
                loop {
                    let msg = tokio::time::timeout(Duration::from_secs(10), rx.next()).await.unwrap().unwrap().unwrap();
                    if let Ok(agl::protocol::WireMsg::Response { id, result, error }) =
                        serde_json::from_str::<agl::protocol::WireMsg>(msg.to_text().unwrap())
                    {
                        return (id, result.unwrap_or_else(|| json!({ "error": error })));
                    }
                }
            };
            ask("1", "threads.changes", json!({ "epoch": "", "cursor": 0 })).await;
            let (_, first) = next().await;
            let first: Changes = serde_json::from_value(first).unwrap();
            assert!(first.reset);

            // Waits for a change; meanwhile another request is answered.
            ask("2", "threads.changes", json!({ "epoch": first.epoch, "cursor": first.cursor })).await;
            ask("3", "machine.info", json!({})).await;
            let (id, info) = next().await;
            assert_eq!(id, "3");
            assert_eq!(info["threads"], 2);

            let t = thread(9_000_003, &["hi"]);
            publish(std::iter::once((&t, Some(Live { running: true, ..Default::default() }))));
            let (id, changed) = next().await;
            assert_eq!(id, "2");
            let changed: Changes = serde_json::from_value(changed).unwrap();
            let update = changed.updates.iter().find(|u| u.id == t.id).unwrap();
            assert!(update.live.running);
            assert_eq!(update.items.len(), 1);

            // A command is the window's to carry out.
            ask("4", "threads.stop", json!({ "id": t.id })).await;
            // The inbox is the process's: other tests' writes pass through it too.
            let (method, reply) = loop {
                let incoming = tokio::time::timeout(Duration::from_secs(10), inbox.next()).await.unwrap().unwrap();
                if let crate::sync::Incoming::Command { method, reply, .. } = incoming {
                    break (method, reply);
                }
            };
            assert_eq!(method, "threads.stop");
            reply.send(Ok(json!({ "ok": true }))).unwrap();
            let (id, done) = next().await;
            assert_eq!(id, "4");
            assert_eq!(done["ok"], true);
            publish(std::iter::empty());
        });
    }

    #[test]
    fn a_new_device_gets_everything_listed() {
        let _turn = lock_test_feed();
        let id = 9_000_002;
        let t = thread(id, &["x"]);
        publish(std::iter::once((&t, None)));
        let changes = take(0);
        assert!(changes.reset);
        assert!(changes.listed.iter().any(|l| l.id == id && l.len == 1));
    }

    #[test]
    fn chunked_fetch_splits_large_threads_and_reassembles_intact() {
        let _turn = lock_test_feed();
        let id = 9_000_051;
        let big = "x".repeat(400);
        let t = thread(id, &["first", "second", &big, "fourth", "fifth"]);
        publish(std::iter::once((&t, Some(Live { running: true, ..Default::default() }))));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut calls = 0usize;
        let assembled = rt
            .block_on(fetch_all_chunks(id, 120, |from, max_bytes| {
                calls += 1;
                async move {
                    let value = serve(
                        "threads.fetch".into(),
                        json!({ "id": id, "from": from, "max_bytes": max_bytes }),
                    )
                    .await?;
                    Ok(serde_json::from_value::<Option<Update>>(value)?)
                }
            }))
            .unwrap()
            .expect("thread should be fetched");
        assert!(calls >= 3, "expected multiple chunks, got {calls}");
        assert_eq!(assembled.from, 0);
        assert!(!assembled.more);
        assert_eq!(assembled.items.len(), 5);
        assert_eq!(assembled.len, 5);
        assert_eq!(assembled.meta.as_ref().map(|m| m.id), Some(id));
        assert!(assembled.live.running);
        assert_eq!(crate::sync::content_hash(&assembled.items), crate::sync::content_hash(&t.items));
        publish(std::iter::empty());
    }

    #[test]
    fn chunked_fetch_stays_compatible_with_legacy_full_responses() {
        let _turn = lock_test_feed();
        let id = 9_000_052;
        let t = thread(id, &["one", "two", "three"]);
        publish(std::iter::once((&t, None)));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut calls = 0usize;
        let assembled = rt
            .block_on(fetch_all_chunks(id, 10, |_from, _max_bytes| {
                calls += 1;
                async move {
                    // Simulate an older server that ignores `from` and `max_bytes`.
                    let value = serve("threads.fetch".into(), json!({ "id": id })).await?;
                    Ok(serde_json::from_value::<Option<Update>>(value)?)
                }
            }))
            .unwrap()
            .expect("legacy response should assemble");
        assert_eq!(calls, 1);
        assert_eq!(assembled.items.len(), 3);
        publish(std::iter::empty());
    }

    #[test]
    fn chunked_fetch_errors_when_transcript_mutates_mid_transfer() {
        let _turn = lock_test_feed();
        let id = 9_000_053;
        let mut t = thread(id, &["a".repeat(80).as_str(), "b".repeat(80).as_str(), "c".repeat(80).as_str()]);
        publish(std::iter::once((&t, None)));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut step = 0usize;
        let result = rt.block_on(fetch_all_chunks(id, 90, |from, max_bytes| {
            step += 1;
            if step == 2 {
                // Rewrite an earlier item that was already transferred in chunk 1.
                t.items[0] = ChatItem::Assistant("mutated-first-item-with-different-weight".into());
                t.updated_at += 1;
                publish(std::iter::once((&t, None)));
            }
            async move {
                let value = serve(
                    "threads.fetch".into(),
                    json!({ "id": id, "from": from, "max_bytes": max_bytes }),
                )
                .await?;
                Ok(serde_json::from_value::<Option<Update>>(value)?)
            }
        }));
        assert!(result.is_err(), "hash mismatch after mid-transfer rewrite must fail so retry restarts");
        publish(std::iter::empty());
    }

    #[test]
    fn serves_includes_cross_device_bot_and_agent_methods() {
        for method in [
            "bots.import_cloud",
            "bots.sync_grok_bot",
            "bots.delete_grok_bot",
            "bots.chat",
            "bots.send",
            "agents.args_get",
            "agents.args_set",
        ] {
            assert!(serves(method), "live::serves must accept {method}");
        }
    }
}
