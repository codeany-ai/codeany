//! Threads across devices.
//!
//! A thread lives on the device its agent runs on, like a Termany workspace:
//! that device's database holds the record everyone else mirrors. Each
//! CodeAny that shares its agents also serves its threads, as the `codeany`
//! service next to `agl` (through the relay, or a paired device's direct
//! link):
//!
//! - `threads.list`: a summary of every thread that runs here;
//! - `threads.get {id}`: one thread in full;
//! - `threads.put {thread}`: a thread another device started or continued
//!   here, written back;
//! - `threads.delete {id}`;
//! - `workspaces.list`, `workspaces.put {workspace}`, `workspaces.delete {id}`:
//!   the workspaces that live here, which every other device shows;
//! - `projects.logo {path}`: a project's logo, as the sidebar shows it;
//! - `git.project {path}`: the current branch and available local branches;
//! - `git.prepare {id, path, branch, worktree}`: prepare a thread's checkout.
//!
//! The other devices poll the list, fetch what changed, and show those
//! threads under the device's name in their sidebar. Continuing one there
//! runs its agent here (as before) and puts the result back, so both
//! devices see the same conversation.
//!
//! That is how devices too old for [`crate::live`] still do it. A device
//! that has it is the only writer of its threads: the others follow its
//! changes as they happen and ask it to act, never writing a copy back.

use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex},
    time::Duration,
};

use agl::protocol::WireMsg;
use anyhow::{Result, anyhow};
use futures::{SinkExt as _, StreamExt as _, channel::mpsc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use crate::{agl_bridge, git, threads::{ChatItem, Thread, Workspace, Worktree}};

type WorktreeCheckout = (std::path::PathBuf, Worktree);

pub const SERVICE: &str = "codeany";
const POLL: Duration = Duration::from_secs(6);
/// Unsettled threads of another device are mirrored; settled ones only
/// when already here.
const MAX_MIRRORED: usize = 60;

/// What changed about a thread, cheaply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    pub updated_at: u64,
    pub items: usize,
    pub title: String,
    pub settled: bool,
    pub agent: String,
    /// How big the last item is: it grows in place while a turn streams.
    #[serde(default)]
    pub last: usize,
    /// What the items say, in short: two copies with as many items can
    /// still differ (each missed a message the other has). 0 from a device
    /// too old to send it.
    #[serde(default)]
    pub content: u64,
}

impl Fingerprint {
    pub fn of(thread: &Thread) -> Self {
        Self {
            updated_at: thread.updated_at,
            items: thread.items.len(),
            title: thread.title.clone(),
            settled: thread.settled,
            agent: thread.agent.clone(),
            last: thread.items.last().map(crate::threads::item_weight).unwrap_or(0),
            content: content_hash(&thread.items),
        }
    }
}

/// A hash of a transcript, the same on every device and version (FNV-1a
/// over each item's kind, weight, and a message's text and attachments).
/// The time a turn ended is left out: each device folds the same turn in
/// at its own moment.
pub(crate) fn content_hash(items: &[ChatItem]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
    };
    for item in items {
        let (kind, weight): (u8, usize) = match item {
            ChatItem::User(message) => {
                eat(message.text.as_bytes());
                for path in &message.images {
                    eat(path.to_string_lossy().as_bytes());
                }
                (0, 0)
            }
            ChatItem::TurnEnd { .. } => (1, 0),
            ChatItem::Assistant(_) => (2, crate::threads::item_weight(item)),
            ChatItem::Thinking(_) => (3, crate::threads::item_weight(item)),
            ChatItem::Error(_) => (4, crate::threads::item_weight(item)),
            ChatItem::Tool { .. } => (5, crate::threads::item_weight(item)),
            ChatItem::Approval { .. } => (6, crate::threads::item_weight(item)),
            ChatItem::Plan(_) => (7, crate::threads::item_weight(item)),
            ChatItem::Handoff { .. } => (8, crate::threads::item_weight(item)),
        };
        eat(&[kind]);
        eat(&(weight as u64).to_le_bytes());
    }
    // 0 stands for "not sent".
    hash.max(1)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Summary {
    pub id: u64,
    #[serde(flatten)]
    pub fp: Fingerprint,
}

/// What the agent panel applies to its store.
pub enum Incoming {
    /// Another device wrote a thread that runs here.
    Put(Thread),
    /// Another device deleted a thread that runs here.
    Delete(u64),
    /// A thread that runs on another device, as that device has it now.
    Mirror(Thread),
    /// Write back the threads kept here for `machine` that it did not list.
    Resend { machine: String, listed: HashSet<u64> },
    /// Another device made a workspace that lives here.
    PutWorkspace(Workspace),
    /// Another device deleted a workspace that lives here.
    DeleteWorkspace(String),
    /// The workspaces that live on `machine` (called `name`), as it has
    /// them now: every one of them shows here.
    Workspaces { machine: String, name: String, list: Vec<Workspace> },
    /// A thread `machine` no longer has.
    Gone { machine: String, id: u64 },
    /// Another device asks the window to act on a thread that runs here
    /// (see [`crate::live`]).
    Command { method: String, params: Value, reply: futures::channel::oneshot::Sender<Result<Value, String>> },
    /// What the owner of threads shown here says about them.
    Live(crate::live::Arrived),
}

struct State {
    /// Threads that run here, as last saved.
    local: HashMap<u64, Thread>,
    /// Workspaces that live here, as last saved.
    workspaces: Vec<Workspace>,
    /// Threads that run on another device: (device, id) → what that device
    /// has, as far as we know; a change from it is pushed there.
    known: HashMap<(String, u64), Fingerprint>,
    /// Changed here, not yet written back to their device.
    dirty: HashMap<(String, u64), Thread>,
    /// Ids each device listed last time, to notice deletions.
    listed: HashMap<String, HashSet<u64>>,
    /// Ids deleted here that their device should drop.
    deletes: Vec<(String, u64, Option<WorktreeCheckout>)>,
    /// Devices whose missing threads the agent panel should write back.
    resend: Vec<String>,
    inbox: Option<mpsc::UnboundedSender<Incoming>>,
    url: Option<String>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State {
        local: HashMap::new(),
        workspaces: Vec::new(),
        known: HashMap::new(),
        dirty: HashMap::new(),
        listed: HashMap::new(),
        deletes: Vec::new(),
        resend: Vec::new(),
        inbox: None,
        url: None,
    })
});
static START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether `machine` keeps its own threads and workspaces for this device
/// to mirror. A server reached over SSH runs no CodeAny: what runs there is
/// kept here alone.
fn mirrors(machine: &str) -> bool {
    !crate::ssh::is_ssh(machine)
}

/// Start syncing; the agent panel applies what arrives. Call once.
pub fn start(threads: &[Thread]) -> mpsc::UnboundedReceiver<Incoming> {
    let (tx, rx) = mpsc::unbounded();
    {
        let mut state = STATE.lock().unwrap();
        state.inbox = Some(tx);
        for thread in threads {
            match &thread.machine {
                None => {
                    state.local.insert(thread.id, thread.clone());
                }
                Some(machine) => {
                    state.known.insert((machine.clone(), thread.id), Fingerprint::of(thread));
                }
            }
        }
    }
    agl_bridge::runtime().spawn(async {
        loop {
            poll().await;
            tokio::time::sleep(POLL).await;
        }
    });
    rx
}

/// After every save: serve the new local threads, and queue changes to
/// other devices' threads for writing back.
pub fn saved(threads: &[Thread]) {
    let mut state = STATE.lock().unwrap();
    // Copy only the local threads that changed since the last save.
    let ids: HashSet<u64> = threads.iter().filter(|t| t.machine.is_none()).map(|t| t.id).collect();
    state.local.retain(|id, _| ids.contains(id));
    for thread in threads.iter().filter(|t| t.machine.is_none()) {
        let fp = Fingerprint::of(thread);
        if state.local.get(&thread.id).map(Fingerprint::of) != Some(fp) {
            state.local.insert(thread.id, thread.clone());
        }
    }
    drop(state);
    crate::live::publish_saved(threads);
    let mut state = STATE.lock().unwrap();
    // A thread nobody wrote in yet is not worth showing elsewhere.
    for thread in threads.iter().filter(|t| !t.items.is_empty()) {
        let Some(machine) = thread.machine.as_ref().filter(|m| mirrors(m)) else { continue };
        // Its owner keeps the record: only what may change here goes there.
        if crate::live::is_live(machine) {
            crate::live::saved(machine, thread);
            continue;
        }
        let key = (machine.clone(), thread.id);
        let fp = Fingerprint::of(thread);
        if state.known.get(&key) != Some(&fp) {
            state.known.insert(key.clone(), fp);
            state.dirty.insert(key, thread.clone());
        }
    }
}

/// After every save: the workspaces that live here, for other devices.
pub fn saved_workspaces(workspaces: &[Workspace]) {
    STATE.lock().unwrap().workspaces = workspaces.iter().filter(|w| w.device.is_none()).cloned().collect();
}

/// Make a workspace on the device it lives on (it keeps the record).
pub async fn put_workspace(machine: String, mut workspace: Workspace) -> anyhow::Result<()> {
    if !mirrors(&machine) {
        return Ok(());
    }
    workspace.device = None;
    workspace.device_name = None;
    agl_bridge::backend_for(Some(&machine), SERVICE)
        .call("workspaces.put", json!({ "workspace": workspace }))
        .await
        .map(|_| ())
}

/// Delete a workspace on the device it lives on.
pub async fn delete_workspace(machine: String, id: String) -> anyhow::Result<()> {
    if !mirrors(&machine) {
        return Ok(());
    }
    agl_bridge::backend_for(Some(&machine), SERVICE)
        .call("workspaces.delete", json!({ "id": id }))
        .await
        .map(|_| ())
}

/// The workspaces that live on `machine`, to mount one here.
pub async fn device_workspaces(machine: String) -> anyhow::Result<Vec<Workspace>> {
    if !mirrors(&machine) {
        return Ok(Vec::new());
    }
    let list = agl_bridge::backend_for(Some(&machine), SERVICE).call("workspaces.list", json!({})).await?;
    Ok(serde_json::from_value(list)?)
}

/// A copy with fingerprint `ours` is behind the record `theirs`: the record
/// has items the copy lacks. Every write goes through this, both ways.
fn behind(ours: &Fingerprint, theirs: &Fingerprint) -> bool {
    theirs.items > ours.items
}

/// A copy with fingerprint `ours` went another way than the record
/// `theirs`: as many items, saying something else (each device saw a turn
/// the other did not write down). The record wins, so every device ends up
/// with one conversation instead of keeping its own.
fn diverged(ours: &Fingerprint, theirs: &Fingerprint) -> bool {
    theirs.items == ours.items && ours.content != 0 && theirs.content != 0 && ours.content != theirs.content
}

/// A write the agent panel did not take (a turn of its own was under way):
/// serve its own copy again, so the writer sees the record moved on and
/// fetches it, instead of taking its copy for written.
pub fn refused(thread: &Thread) {
    if thread.machine.is_none() {
        STATE.lock().unwrap().local.insert(thread.id, thread.clone());
    }
}

/// Queue threads kept here for writing back to their device.
pub fn resend(threads: &[Thread]) {
    let mut state = STATE.lock().unwrap();
    for thread in threads {
        if let Some(machine) = thread.machine.as_ref().filter(|m| mirrors(m)) {
            state.dirty.insert((machine.clone(), thread.id), thread.clone());
        }
    }
}

/// Deleted here: delete it on its device too.
pub fn deleted(machine: &str, id: u64, checkout: Option<WorktreeCheckout>) {
    if !mirrors(machine) {
        return;
    }
    let mut state = STATE.lock().unwrap();
    let key = (machine.to_string(), id);
    state.known.remove(&key);
    state.dirty.remove(&key);
    state.deletes.push((key.0, id, checkout));
}

/// Have the window carry out another device's request; false when no
/// window takes requests.
pub fn send_command(method: String, params: Value, reply: futures::channel::oneshot::Sender<Result<Value, String>>) -> bool {
    match &STATE.lock().unwrap().inbox {
        Some(tx) => tx.unbounded_send(Incoming::Command { method, params, reply }).is_ok(),
        None => false,
    }
}

/// What an owner said, for the window.
pub fn arrived(arrived: crate::live::Arrived) {
    send(Incoming::Live(arrived));
}

fn send(incoming: Incoming) {
    if let Some(tx) = &STATE.lock().unwrap().inbox {
        let _ = tx.unbounded_send(incoming);
    }
}

// ---- Serving ----------------------------------------------------------------

/// The local URL of this device's thread service, started on first use.
pub async fn server_url() -> Result<String> {
    let _guard = START.lock().await;
    if let Some(url) = STATE.lock().unwrap().url.clone() {
        return Ok(url);
    }
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let url = format!("ws://127.0.0.1:{port}/sync?token={token}");
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let token = token.clone();
            tokio::spawn(async move {
                let check = |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                             resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    let ok = req.uri().query().is_some_and(|q| q.split('&').any(|kv| kv == format!("token={token}")));
                    if ok {
                        Ok(resp)
                    } else {
                        let mut refused = tokio_tungstenite::tungstenite::handshake::server::ErrorResponse::new(None);
                        *refused.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                        Err(refused)
                    }
                };
                if let Ok(ws) = tokio_tungstenite::accept_hdr_async(socket, check).await {
                    serve(ws).await;
                }
            });
        }
    });
    STATE.lock().unwrap().url = Some(url.clone());
    Ok(url)
}

async fn serve(ws: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>) {
    let (mut sink, mut stream) = ws.split();
    // Requests are answered as they finish: one waiting for changes
    // (`threads.changes`) holds up no other.
    let (replies, mut outgoing) = mpsc::unbounded::<String>();
    let writer = async move {
        while let Some(reply) = outgoing.next().await {
            if sink.send(Message::Text(reply.into())).await.is_err() {
                break;
            }
        }
    };
    let reader = async move {
        while let Some(Ok(msg)) = stream.next().await {
            let Message::Text(text) = msg else {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
                continue;
            };
            let Ok(WireMsg::Request { id, method, params }) = serde_json::from_str::<WireMsg>(&text) else { continue };
            let replies = replies.clone();
            tokio::spawn(async move {
                let handled = answer(method, params).await;
                let (result, error) = match handled {
                    Ok(value) => (Some(value), None),
                    Err(err) => (None, Some(format!("{err:#}"))),
                };
                let _ = replies.unbounded_send(WireMsg::Response { id, result, error }.to_json());
            });
        }
    };
    tokio::select! {
        _ = writer => {}
        _ = reader => {}
    }
}

async fn answer(method: String, params: Value) -> Result<Value> {
    if crate::live::serves(&method) {
        crate::live::serve(method, params).await
    } else if method == "projects.logo" {
        // It walks the project's folder: off the socket's thread.
        tokio::task::spawn_blocking(move || project_logo(params))
            .await
            .unwrap_or_else(|err| Err(anyhow!("{err}")))
    } else if method == "files.put" {
        tokio::task::spawn_blocking(move || put_file(params))
            .await
            .unwrap_or_else(|err| Err(anyhow!("{err}")))
    } else if method.starts_with("git.") || method == "threads.delete" {
        tokio::task::spawn_blocking(move || handle(&method, params))
            .await
            .unwrap_or_else(|err| Err(anyhow!("{err}")))
    } else {
        handle(&method, params)
    }
}

/// `projects.logo {path}`: the logo the sidebar shows for a project here, a
/// PNG in base64 (`{png}`), or null when it has none.
fn project_logo(params: Value) -> Result<Value> {
    use base64::Engine as _;
    let path = params["path"].as_str().ok_or_else(|| anyhow!("path is required"))?;
    let path = std::path::Path::new(path);
    if !path.is_absolute() || !path.is_dir() {
        return Ok(Value::Null);
    }
    Ok(match crate::project_avatar::logo_png(path) {
        Some(png) => json!({ "png": base64::engine::general_purpose::STANDARD.encode(png) }),
        None => Value::Null,
    })
}

/// `files.put {name, data}`: save a file another device attached to a
/// message for an agent here (`data` is base64); answers with its `{path}`.
fn put_file(params: Value) -> Result<Value> {
    use base64::Engine as _;
    let name = params["name"].as_str().ok_or_else(|| anyhow!("name is required"))?;
    // Only the file's own name: nothing that climbs out of the folder.
    let name = name.rsplit(['/', '\\', ':']).next().unwrap_or("").trim();
    let name = if name.is_empty() || name == "." || name == ".." { "file" } else { name };
    let data = params["data"].as_str().ok_or_else(|| anyhow!("data is required"))?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(data)?;
    let dir = crate::paths::images().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(name);
    std::fs::write(&path, bytes)?;
    Ok(json!({ "path": path }))
}

fn handle(method: &str, params: Value) -> Result<Value> {
    match method {
        "threads.list" => {
            let state = STATE.lock().unwrap();
            let list: Vec<Summary> = state
                .local
                .values()
                .filter(|t| !t.items.is_empty())
                .map(|t| Summary { id: t.id, fp: Fingerprint::of(t) })
                .collect();
            Ok(serde_json::to_value(list)?)
        }
        "threads.get" => {
            let id = params["id"].as_u64().ok_or_else(|| anyhow!("id is required"))?;
            let state = STATE.lock().unwrap();
            Ok(serde_json::to_value(state.local.get(&id))?)
        }
        "threads.put" => {
            let mut thread: Thread = serde_json::from_value(params["thread"].clone())?;
            // It runs here: from this device's side it is a local thread.
            thread.machine = None;
            thread.machine_name = None;
            let mut state = STATE.lock().unwrap();
            // A copy older than the record here (made before turns it has
            // not seen, kept while its device slept) would cut those turns
            // off. Refused, so the writer fetches the record instead of
            // taking its copy for written.
            if let Some(here) = state.local.get(&thread.id)
                && behind(&Fingerprint::of(&thread), &Fingerprint::of(here))
            {
                return Err(anyhow!("this copy of the thread is behind the one here"));
            }
            state.local.insert(thread.id, thread.clone());
            drop(state);
            send(Incoming::Put(thread));
            Ok(json!({ "ok": true }))
        }
        "threads.delete" => {
            let id = params["id"].as_u64().ok_or_else(|| anyhow!("id is required"))?;
            let stored = STATE.lock().unwrap().local.remove(&id);
            // A worktree can exist before the first turn is mirrored.
            if stored.as_ref().is_none_or(|thread| thread.worktree.is_none())
                && let Some((project, worktree)) =
                    serde_json::from_value::<Option<WorktreeCheckout>>(params["checkout"].clone())?
            {
                match worktree.validate_on_host(&project, id) {
                    Ok(()) => worktree.cleanup(),
                    Err(err) => eprintln!("codeany: kept worktree {}: {err}", worktree.path.display()),
                }
            }
            send(Incoming::Delete(id));
            Ok(json!({ "ok": true }))
        }
        "workspaces.list" => Ok(serde_json::to_value(&STATE.lock().unwrap().workspaces)?),
        "workspaces.delete" => {
            let id = params["id"].as_str().ok_or_else(|| anyhow!("id is required"))?;
            send(Incoming::DeleteWorkspace(id.to_string()));
            Ok(json!({ "ok": true }))
        }
        "workspaces.put" => {
            let mut workspace: Workspace = serde_json::from_value(params["workspace"].clone())?;
            workspace.device = None;
            workspace.device_name = None;
            send(Incoming::PutWorkspace(workspace));
            Ok(json!({ "ok": true }))
        }
        "git.project" => {
            let path = params["path"].as_str().ok_or_else(|| anyhow!("path is required"))?;
            Ok(serde_json::to_value(git::ProjectGit::read(std::path::Path::new(path)))?)
        }
        "git.prepare" => {
            let id = params["id"].as_u64().ok_or_else(|| anyhow!("id is required"))?;
            let path = params["path"].as_str().ok_or_else(|| anyhow!("path is required"))?;
            let project = std::path::Path::new(path);
            let worktree: Option<Worktree> = serde_json::from_value(params["worktree"].clone())?;
            let branch = params["branch"].as_str();
            let cwd = if let Some(worktree) = worktree {
                worktree.validate_on_host(project, id).map_err(|err| anyhow!(err))?;
                worktree.prepare(branch).map_err(|err| anyhow!(err))?;
                worktree.dir_for(project)
            } else {
                if let Some(branch) = branch {
                    git::switch_branch(project, branch).map_err(|err| anyhow!(err))?;
                }
                project.to_path_buf()
            };
            Ok(json!({ "cwd": cwd }))
        }
        "machine.info" => Ok(json!({ "name": crate::remote::this_name(), "threads": 2 })),
        // The folder of a thread with no project, as this device gives its own.
        "threads.dir" => {
            let id = params["id"].as_u64().ok_or_else(|| anyhow!("id is required"))?;
            let dir = crate::paths::thread_dir(id);
            std::fs::create_dir_all(&dir)?;
            Ok(json!({ "path": dir }))
        }
        other => Err(anyhow!("unknown method '{other}'")),
    }
}

// ---- Mirroring other devices ------------------------------------------------

async fn poll() {
    // Write back first, so a list never undoes a change made here.
    let (dirty, deletes) = {
        let mut state = STATE.lock().unwrap();
        (state.dirty.clone(), std::mem::take(&mut state.deletes))
    };
    let reachable: HashMap<String, String> = crate::remote::cached_devices()
        .into_iter()
        .filter(|d| !d.is_self && d.usable())
        .map(|d| (d.id.clone(), d.name.clone()))
        .collect();
    let mut failed_deletes = Vec::new();
    for (machine, id, checkout) in deletes {
        if !reachable.contains_key(&machine) {
            failed_deletes.push((machine, id, checkout));
            continue;
        }
        let call = agl_bridge::backend_for(Some(&machine), SERVICE).call("threads.delete", json!({ "id": id, "checkout": checkout }));
        if call.await.is_err() {
            failed_deletes.push((machine, id, checkout));
        }
    }
    if !failed_deletes.is_empty() {
        STATE.lock().unwrap().deletes.extend(failed_deletes);
    }
    // Never written blind: each device's threads as it has them now.
    let mut records: HashMap<String, HashMap<u64, Fingerprint>> = HashMap::new();
    for (machine, _) in dirty.keys() {
        if records.contains_key(machine) || !reachable.contains_key(machine) {
            continue;
        }
        let Ok(list) = agl_bridge::backend_for(Some(machine), SERVICE).call("threads.list", json!({})).await else { continue };
        let Ok(list) = serde_json::from_value::<Vec<Summary>>(list) else { continue };
        records.insert(machine.clone(), list.into_iter().map(|s| (s.id, s.fp)).collect());
    }
    for ((machine, id), mut thread) in dirty {
        let Some(record) = records.get(&machine) else { continue };
        let fp = Fingerprint::of(&thread);
        if record.get(&id).is_some_and(|theirs| behind(&fp, theirs) || diverged(&fp, theirs)) {
            // The device continued it past this copy (another device, or its
            // own window, while this one was away), or wrote the same turns
            // down otherwise: its record wins, and the list below fetches it.
            let mut state = STATE.lock().unwrap();
            if state.dirty.get(&(machine.clone(), id)).is_some_and(|t| Fingerprint::of(t) == fp) {
                state.dirty.remove(&(machine.clone(), id));
            }
            // Known as this copy, which the record is not: fetched even when settled.
            state.known.insert((machine.clone(), id), fp);
            continue;
        }
        thread.machine = None;
        thread.machine_name = None;
        let call = agl_bridge::backend_for(Some(&machine), SERVICE)
            .call("threads.put", json!({ "thread": thread }));
        if call.await.is_ok() {
            let mut state = STATE.lock().unwrap();
            if state.dirty.get(&(machine.clone(), id)).is_some_and(|t| Fingerprint::of(t) == fp) {
                state.dirty.remove(&(machine, id));
            }
        }
    }

    for (machine, name) in reachable {
        let backend = agl_bridge::backend_for(Some(&machine), SERVICE);
        // An older CodeAny there has no workspaces to list.
        if let Ok(list) = backend.call("workspaces.list", json!({})).await {
            if let Ok(list) = serde_json::from_value::<Vec<Workspace>>(list) {
                send(Incoming::Workspaces { machine: machine.clone(), name: name.clone(), list });
            }
        }
        // Its threads arrive as they change, when it keeps their record.
        crate::live::follow(machine.clone());
        if crate::live::is_live(&machine) {
            continue;
        }
        let Ok(list) = backend.call("threads.list", json!({})).await else { continue };
        let Ok(list) = serde_json::from_value::<Vec<Summary>>(list) else { continue };
        let ids: HashSet<u64> = list.iter().map(|s| s.id).collect();
        let (wanted, gone) = {
            let mut state = STATE.lock().unwrap();
            let mut fresh: Vec<&Summary> = list
                .iter()
                .filter(|s| {
                    let key = (machine.clone(), s.id);
                    let here = state.known.get(&key);
                    // Ours not yet written back wins until it is.
                    // A settled one is fetched too when a copy came here
                    // through another route to the device (it replaces that).
                    let elsewhere = || state.known.keys().any(|(m, id)| *id == s.id && m != &machine);
                    !state.dirty.contains_key(&key)
                        && here != Some(&s.fp)
                        && (here.is_some() || !s.fp.settled || elsewhere())
                })
                .collect();
            fresh.sort_by_key(|s| std::cmp::Reverse(s.fp.updated_at));
            let unknown: Vec<u64> = fresh
                .iter()
                .filter(|s| !state.known.contains_key(&(machine.clone(), s.id)))
                .skip(MAX_MIRRORED)
                .map(|s| s.id)
                .collect();
            let wanted: Vec<u64> = fresh.iter().map(|s| s.id).filter(|id| !unknown.contains(id)).collect();
            let gone: Vec<u64> = match state.listed.insert(machine.clone(), ids.clone()) {
                // Listed before and not now: deleted there.
                Some(before) => before
                    .difference(&ids)
                    .copied()
                    .filter(|id| !state.dirty.contains_key(&(machine.clone(), *id)))
                    .collect(),
                // The first list since launch: a thread kept here that the
                // device lacks may never have reached it; write it back
                // rather than lose it.
                None => {
                    state.resend.push(machine.clone());
                    Vec::new()
                }
            };
            (wanted, gone)
        };
        let resend = std::mem::take(&mut STATE.lock().unwrap().resend);
        if resend.contains(&machine) {
            send(Incoming::Resend { machine: machine.clone(), listed: ids.clone() });
        }
        for id in gone {
            STATE.lock().unwrap().known.remove(&(machine.clone(), id));
            send(Incoming::Gone { machine: machine.clone(), id });
        }
        for id in wanted {
            let Ok(value) = backend.call("threads.get", json!({ "id": id })).await else { continue };
            let Ok(Some(mut thread)) = serde_json::from_value::<Option<Thread>>(value) else { continue };
            thread.machine = Some(machine.clone());
            thread.machine_name = Some(name.clone());
            STATE.lock().unwrap().known.insert((machine.clone(), id), Fingerprint::of(&thread));
            send(Incoming::Mirror(thread));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::threads::ChatItem;

    #[test]
    fn copies_that_each_missed_a_message_are_told_apart() {
        let mut base = Thread::new(None, "claude".into(), "full".into());
        base.items.push(ChatItem::User("hello".into()));
        base.items.push(ChatItem::Error("limit".into()));
        base.items.push(ChatItem::TurnEnd { ms: Some(5), at: Some(1) });

        // Each device has its own message, and the other's reply only.
        let mut here = base.clone();
        here.items.push(ChatItem::User("hi".into()));
        here.items.push(ChatItem::Assistant("hello there".into()));
        here.items.push(ChatItem::TurnEnd { ms: Some(7), at: Some(100) });
        let mut there = base.clone();
        there.items.push(ChatItem::Assistant("hello there".into()));
        there.items.push(ChatItem::TurnEnd { ms: Some(7), at: Some(100) });
        there.items.push(ChatItem::User("hello".into()));
        there.updated_at = here.updated_at;

        let (ours, theirs) = (Fingerprint::of(&there), Fingerprint::of(&here));
        assert_eq!(ours.items, theirs.items);
        assert!(!behind(&ours, &theirs));
        assert!(diverged(&ours, &theirs));

        // The same turns folded in at different moments are the same conversation.
        let mut later = here.clone();
        later.items.pop();
        later.items.push(ChatItem::TurnEnd { ms: Some(7), at: Some(101) });
        assert!(!diverged(&Fingerprint::of(&later), &theirs));

        // A device too old to send a hash is judged as before.
        let old = Fingerprint { content: 0, ..theirs };
        assert!(!diverged(&ours, &old));
    }

    #[test]
    fn a_copy_behind_the_record_here_is_refused() {
        let mut record = Thread::new(None, "claude".into(), "full".into());
        record.items.push(ChatItem::User("hi".into()));
        record.items.push(ChatItem::Assistant("hello".into()));
        STATE.lock().unwrap().local.insert(record.id, record.clone());

        // Made before the reply: writing it would cut the reply off.
        let mut stale = record.clone();
        stale.items.truncate(1);
        let put = |thread: &Thread| handle("threads.put", json!({ "thread": thread }));
        assert!(put(&stale).is_err());
        assert_eq!(STATE.lock().unwrap().local[&record.id].items.len(), 2);

        // One that goes on from it is taken.
        let mut next = record.clone();
        next.items.push(ChatItem::User("more".into()));
        assert!(put(&next).is_ok());
        assert_eq!(STATE.lock().unwrap().local[&record.id].items.len(), 3);
        STATE.lock().unwrap().local.remove(&record.id);
    }
}
