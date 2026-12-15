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
//! What lives on another device is never kept here. While it is connected
//! this device lists its workspaces each round and follows its threads as
//! they change ([`crate::live`]), asking it to act on them; when it goes,
//! they go too, and its workspaces show as unavailable. A device too old to
//! answer `threads.changes` shows as needing an update. `threads.list`,
//! `threads.get` and `threads.put` are still served for such older devices.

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

use crate::{
    agl_bridge,
    bots::{Bot, Group},
    git,
    tasks::ScheduledTask,
    threads::{ChatItem, Thread, Workspace, Worktree},
};

type WorktreeCheckout = (std::path::PathBuf, Worktree);

pub const SERVICE: &str = "codeany";
const POLL: Duration = Duration::from_secs(6);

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
            ChatItem::Question { .. } => (9, crate::threads::item_weight(item)),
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
    /// Another device made a workspace that lives here.
    PutWorkspace(Workspace),
    /// Another device deleted a workspace that lives here.
    DeleteWorkspace(String),
    /// The workspaces that live on `machine` (called `name`), as it has
    /// them now: every one of them shows here.
    Workspaces { machine: String, name: String, list: Vec<Workspace> },
    /// The bots and groups that live on `machine`, as it has them now.
    Bots { machine: String, bots: Vec<Bot>, groups: Vec<Group> },
    /// The scheduled tasks that live on `machine`, as it has them now.
    Tasks { machine: String, name: String, tasks: Vec<ScheduledTask> },
    /// Another device asks the window to act on a thread that runs here
    /// (see [`crate::live`]).
    Command { method: String, params: Value, reply: futures::channel::oneshot::Sender<Result<Value, String>> },
    /// What the owner of threads shown here says about them.
    Live(crate::live::Arrived),
    /// CodeAny answers on server `machine`: what this machine kept for it
    /// moves there.
    MoveToServer { machine: String },
}

struct State {
    /// Threads that run here, as last saved.
    local: HashMap<u64, Thread>,
    /// Bot chats and member threads that legacy `threads.put` must never overwrite.
    private: HashSet<u64>,
    /// Hidden member/topic threads that `threads.delete` must not remove directly.
    bot_members: HashSet<u64>,
    /// Workspaces that live here, as last saved.
    workspaces: Vec<Workspace>,
    /// Bots and groups that live here, as last saved.
    bots: Vec<Bot>,
    groups: Vec<Group>,
    /// Devices whose CodeAny answered `unknown method` to `bots.list`.
    bots_unsupported: HashSet<String>,
    /// Version and self-update capability reported by remote devices' `machine.info`.
    device_meta: HashMap<String, (Option<String>, bool)>,
    /// Last measured round-trip latency (ms) of `machine.info` per remote device.
    device_rtt: HashMap<String, u32>,
    /// Ids deleted here that their device should drop.
    deletes: Vec<(String, u64, Option<WorktreeCheckout>)>,
    inbox: Option<mpsc::UnboundedSender<Incoming>>,
    url: Option<String>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State {
        local: HashMap::new(),
        private: HashSet::new(),
        bot_members: HashSet::new(),
        workspaces: Vec::new(),
        bots: Vec::new(),
        groups: Vec::new(),
        bots_unsupported: HashSet::new(),
        device_meta: HashMap::new(),
        device_rtt: HashMap::new(),
        deletes: Vec::new(),
        inbox: None,
        url: None,
    })
});
static START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether `machine` keeps its own threads and workspaces for this device
/// to mirror. Legacy SSH records stay here until migration commits.
fn mirrors(machine: &str) -> bool {
    !crate::ssh::is_ssh(machine) || crate::ssh::keeps_own(machine)
}

/// Start syncing; the agent panel applies what arrives. Call once.
pub fn start(threads: &[Thread]) -> mpsc::UnboundedReceiver<Incoming> {
    let (tx, rx) = mpsc::unbounded();
    {
        let mut state = STATE.lock().unwrap();
        state.inbox = Some(tx);
        state.private = threads.iter().filter(|t| t.is_bot_space()).map(|t| t.id).collect();
        state.bot_members = threads.iter().filter(|t| t.member_of.is_some()).map(|t| t.id).collect();
        for thread in threads.iter().filter(|t| t.machine.is_none() && !t.is_bot_space()) {
            state.local.insert(thread.id, thread.clone());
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

/// After every save: serve the new local threads, and send what changed
/// here on another device's thread (a title, archiving) to that device,
/// which keeps it.
pub fn saved(threads: &[Thread]) {
    let mut state = STATE.lock().unwrap();
    // Copy only the local threads that changed since the last save.
    state.private = threads.iter().filter(|t| t.is_bot_space()).map(|t| t.id).collect();
    state.bot_members = threads.iter().filter(|t| t.member_of.is_some()).map(|t| t.id).collect();
    let local = |t: &&Thread| t.machine.is_none() && !t.is_bot_space();
    let ids: HashSet<u64> = threads.iter().filter(local).map(|t| t.id).collect();
    state.local.retain(|id, _| ids.contains(id));
    for thread in threads.iter().filter(local) {
        let fp = Fingerprint::of(thread);
        if state.local.get(&thread.id).map(Fingerprint::of) != Some(fp) {
            state.local.insert(thread.id, thread.clone());
        }
    }
    drop(state);
    crate::live::publish_saved(threads);
    for thread in threads {
        if let Some(machine) = thread.machine.as_ref().filter(|m| thread.member_of.is_none() && mirrors(m)) {
            crate::live::saved(machine, thread);
        }
    }
}

/// After every save: the workspaces that live here, for other devices.
pub fn saved_workspaces(workspaces: &[Workspace]) {
    STATE.lock().unwrap().workspaces = workspaces.iter().filter(|w| w.device.is_none()).cloned().collect();
}

/// After every save: the bots and groups that live here, for other devices.
pub fn saved_bots(bots: &[Bot], groups: &[Group]) {
    let mut state = STATE.lock().unwrap();
    state.bots = bots.iter().filter(|b| b.device.is_none()).cloned().collect();
    state.groups = groups.iter().filter(|g| g.device.is_none()).cloned().collect();
}

/// Devices whose CodeAny does not yet serve `bots.list`.
pub fn bots_unsupported() -> HashSet<String> {
    STATE.lock().unwrap().bots_unsupported.clone()
}

/// Version and self-update capability reported by `machine`'s `machine.info`.
pub fn device_meta(machine: &str) -> Option<(Option<String>, bool)> {
    STATE.lock().unwrap().device_meta.get(machine).cloned()
}

/// Last measured round-trip latency (ms) to `machine` over its sync channel.
pub fn device_rtt(machine: &str) -> Option<u32> {
    STATE.lock().unwrap().device_rtt.get(machine).copied()
}

/// Actively probe `machine.info` on every configured SSH server so version,
/// self-update capability, and SSH RTT refresh immediately on demand.
pub async fn probe_ssh_servers() {
    let tasks: Vec<_> = crate::ssh::servers()
        .into_iter()
        .map(|server| {
            let machine = server.machine();
            tokio::spawn(async move {
                let backend = agl_bridge::backend_for(Some(&machine), SERVICE);
                let _ = tokio::time::timeout(Duration::from_secs(8), poll_machine_info(&machine, &backend)).await;
            })
        })
        .collect();
    for task in tasks {
        let _ = task.await;
    }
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


/// A write the agent panel did not take (a turn of its own was under way):
/// serve its own copy again, so the writer sees the record moved on and
/// fetches it, instead of taking its copy for written.
pub fn refused(thread: &Thread) {
    if thread.machine.is_none() && !thread.is_bot_space() {
        STATE.lock().unwrap().local.insert(thread.id, thread.clone());
    }
}

/// Deleted here: delete it on its device too.
pub fn deleted(machine: &str, id: u64, checkout: Option<WorktreeCheckout>) {
    if !mirrors(machine) {
        return;
    }
    STATE.lock().unwrap().deletes.push((machine.to_string(), id, checkout));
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

/// `~/.codeany/core.json`: where the engine running here serves its
/// threads (`{pid, port, token}`), for a device that reaches this machine
/// over SSH and tunnels to that port. Only this user may read it.
pub fn core_file() -> std::path::PathBuf {
    crate::paths::home().join("core.json")
}

pub async fn write_core_file() -> Result<()> {
    let url = url::Url::parse(&server_url().await?)?;
    let token = url.query_pairs().find(|(k, _)| k == "token").ok_or_else(|| anyhow!("missing service token"))?.1.into_owned();
    let agent = agl_bridge::local_endpoint().await?;
    let info = json!({
        "pid": std::process::id(), "port": url.port(), "token": token, "version": env!("CARGO_PKG_VERSION"),
        "agent": { "port": agent.port, "token": agent.token }
    });
    agl::config::write_private(&core_file(), &serde_json::to_vec(&info)?)
}

/// The engine here stops: no one is to tunnel to it any more.
pub fn remove_core_file() {
    remove_core_file_if_pid(std::process::id());
}

pub fn remove_core_file_if_pid(pid: u32) {
    let path = core_file();
    let ours = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|info| info["pid"].as_u64() == Some(u64::from(pid)));
    if ours {
        let _ = std::fs::remove_file(path);
    }
}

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
        loop {
            let (socket, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(err) => {
                    eprintln!("codeany: sync listener accept error: {err}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let token = token.clone();
            tokio::spawn(async move {
                const ROUTE_SYNC: u8 = 0;
                const ROUTE_BROWSER: u8 = 1;
                const ROUTE_PTY: u8 = 2;
                let route = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(ROUTE_SYNC));
                let route_flag = route.clone();
                let check = move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                                  mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    let ok = req.uri().query().is_some_and(|q| q.split('&').any(|kv| kv == format!("token={token}")));
                    if ok {
                        match req.uri().path() {
                            "/browser" => route_flag.store(ROUTE_BROWSER, std::sync::atomic::Ordering::Relaxed),
                            "/pty" => {
                                route_flag.store(ROUTE_PTY, std::sync::atomic::Ordering::Relaxed);
                                resp.headers_mut().insert(
                                    "x-codeany-service",
                                    tokio_tungstenite::tungstenite::http::HeaderValue::from_static("pty"),
                                );
                            }
                            _ => {}
                        }
                        Ok(resp)
                    } else {
                        let mut refused = tokio_tungstenite::tungstenite::handshake::server::ErrorResponse::new(None);
                        *refused.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                        Err(refused)
                    }
                };
                if let Ok(ws) = tokio_tungstenite::accept_hdr_async(socket, check).await {
                    match route.load(std::sync::atomic::Ordering::Relaxed) {
                        ROUTE_BROWSER => crate::browser_host::serve(ws).await,
                        ROUTE_PTY => crate::pty_host::proxy_or_serve(ws).await,
                        _ => serve(ws).await,
                    }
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

/// One request to this device's `codeany` service, as another device (or the
/// command, for this one) sends it.
pub async fn answer(method: String, params: Value) -> Result<Value> {
    if crate::live::serves(&method) {
        crate::live::serve(method, params).await
    } else if method.starts_with("connectors.") {
        crate::connany::serve_sync(&method, params).await
    } else if method.starts_with("fastclaw.") {
        crate::fastclaw::serve_sync(&method, params).await
    } else if method.starts_with("grok_bot.") {
        crate::grok_bot::serve_sync(&method, params).await
    } else if method.starts_with("imc.") {
        crate::imc::serve_sync(&method, params).await
    } else if matches!(method.as_str(), "workspace.tool_call" | "workspace.tool_call.v2") {
        crate::remote_workspace::serve_tool_call(params).await
    } else if method == "remote_agent.prepare_session" {
        crate::remote_workspace::prepare_agent_session(params).await
    } else if method == "remote_agent.cleanup_session" {
        if let Some(id) = params["thread_id"].as_u64() {
            crate::remote_workspace::cleanup_shadow_dir(id);
        }
        Ok(json!({ "ok": true }))
    } else if crate::fs_ops::handles(&method) {
        tokio::task::spawn_blocking(move || crate::fs_ops::serve(&method, params))
            .await
            .unwrap_or_else(|err| Err(anyhow!("{err}")))
    } else if method == "automation.config" {
        if params.as_object().is_some_and(|m| !m.is_empty()) {
            let updated = crate::automation::update_policy(&params)?;
            crate::mcp_launch::sync_automation_mcp_configs();
            Ok(serde_json::to_value(updated)?)
        } else {
            Ok(serde_json::to_value(crate::automation::policy())?)
        }
    } else if method == "computer.permissions" {
        let request = params["request"].as_bool().unwrap_or(false);
        crate::computer_use::permissions(request).await
    } else if method == "computer.call" {
        let action = params["action"]
            .as_str()
            .or_else(|| params["tool"].as_str())
            .ok_or_else(|| anyhow!("action is required"))?;
        let args = params.get("args").cloned().unwrap_or_else(|| json!({}));
        let session = params["session"].as_str().unwrap_or("default");
        let include_images = params["include_images"].as_bool().unwrap_or(false);
        crate::computer_use::call(action, args, session, include_images).await
    } else if method == "computer.stop" {
        let session = params["session"].as_str().unwrap_or("default");
        crate::computer_use::stop(session).await
    } else if method == "computer.reset" {
        let session = params["session"].as_str().unwrap_or("default");
        crate::computer_use::reset(session).await
    } else if method == "terminal.sessions" {
        let sessions = crate::pty_host::list_mux_sessions_remote().await;
        Ok(json!({ "sessions": sessions }))
    } else if method == "terminal.send" {
        let id = params["id"].as_str().ok_or_else(|| anyhow!("id is required"))?;
        let text = params["text"].as_str().unwrap_or("");
        let enter = params["enter"].as_bool().unwrap_or(true);
        crate::pty_host::send_mux_input_remote(id, text, enter).await?;
        Ok(json!({ "ok": true }))
    } else if method == "terminal.read" {
        let id = params["id"].as_str().ok_or_else(|| anyhow!("id is required"))?;
        let lines = params["lines"].as_u64().unwrap_or(80).clamp(1, 2000) as usize;
        let raw = params["raw"].as_bool().unwrap_or(false);
        let (text, meta) = crate::pty_host::read_mux_output_remote(id, lines, raw).await?;
        Ok(json!({ "text": text, "meta": meta }))
    } else if method == "terminal.status" {
        let meta = crate::pty_host::set_mux_status_remote(&params).await?;
        Ok(json!({ "ok": true, "meta": meta }))
    } else if method == "terminal.kill" {
        let id = params["id"].as_str().ok_or_else(|| anyhow!("id is required"))?;
        let killed = crate::pty_host::kill_mux_session_remote(id).await;
        Ok(json!({ "ok": true, "killed": killed }))
    } else if method == "browser.status" {
        Ok(crate::browser_use::status().await)
    } else if method == "browser.call" {
        let action = params["action"]
            .as_str()
            .or_else(|| params["tool"].as_str())
            .ok_or_else(|| anyhow!("action is required"))?;
        let args = params.get("args").cloned().unwrap_or_else(|| json!({}));
        let mode = params["mode"].as_str().unwrap_or("auto");
        let session = params["session"].as_str().unwrap_or("default");
        let include_images = params["include_images"].as_bool().unwrap_or(false);
        crate::browser_use::call(action, args, mode, session, include_images).await
    } else if method == "browser.stop" {
        let session = params["session"].as_str().unwrap_or("default");
        Ok(crate::browser_use::stop(session).await)
    } else if method == "browser.install_host" {
        let ids: Vec<String> = params["extension_ids"]
            .as_array()
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        crate::browser_bridge::install_manifests(&ids)
    } else if method == "agents.list" {
        if params["check_updates"].as_bool().unwrap_or(false) {
            let updates = crate::agl_bridge::backend(None).check_updates().await?;
            let map: serde_json::Map<String, Value> = updates
                .into_iter()
                .map(|(k, v)| (k, json!({ "latest": v.latest, "available": v.available })))
                .collect();
            Ok(Value::Object(map))
        } else {
            let agents = crate::agl_bridge::backend(None).detect().await?;
            Ok(serde_json::to_value(agents)?)
        }
    } else if method == "agents.config_get" {
        let agent = params["agent"]
            .as_str()
            .ok_or_else(|| anyhow!("agent is required"))?
            .to_string();
        let args: Vec<String> = match crate::live::serve("agents.args_get".into(), json!({ "agent": agent })).await {
            Ok(val) => serde_json::from_value(val["args"].clone()).unwrap_or_default(),
            Err(_) => crate::db::Db::open(&crate::paths::database())
                .ok()
                .and_then(|db| db.setting::<HashMap<String, Vec<String>>>("agent_args"))
                .and_then(|mut map| map.remove(&agent))
                .unwrap_or_default(),
        };
        let snapshot = crate::agl_bridge::local_agent_config(&agent, args);
        Ok(serde_json::to_value(snapshot)?)
    } else if method == "agents.launch_set" {
        let agent = params["agent"]
            .as_str()
            .ok_or_else(|| anyhow!("agent is required"))?
            .to_string();
        let set_launch = params["set_launch"].as_bool().unwrap_or(true);
        if set_launch {
            let source = params["source"].as_str().map(str::to_string);
            let new_protocol = match params["new_protocol"].as_str() {
                Some(name) => Some(
                    crate::agl_bridge::parse_protocol(name)
                        .ok_or_else(|| anyhow!("unknown agent protocol `{name}`"))?,
                ),
                None => None,
            };
            let name = params["name"].as_str().unwrap_or("").to_string();
            let command = params["command"].as_str().map(str::to_string);
            let env: Vec<(String, String)> = serde_json::from_value(params["env"].clone()).unwrap_or_default();
            crate::agl_bridge::set_agent_launch(agent.clone(), source, new_protocol, name, command, env).await?;
        }
        if let Some(args_val) = params.get("args") {
            let args: Vec<String> = serde_json::from_value(args_val.clone()).unwrap_or_default();
            if crate::live::serve("agents.args_set".into(), json!({ "agent": agent, "args": args }))
                .await
                .is_err()
            {
                if let Ok(db) = crate::db::Db::open(&crate::paths::database()) {
                    let mut map: HashMap<String, Vec<String>> = db.setting("agent_args").unwrap_or_default();
                    if args.is_empty() {
                        map.remove(&agent);
                    } else {
                        map.insert(agent, args);
                    }
                    db.set_setting("agent_args", &map);
                }
            }
        }
        Ok(json!({ "ok": true }))
    } else if method == "agents.delete" {
        let agent = params["agent"]
            .as_str()
            .ok_or_else(|| anyhow!("agent is required"))?
            .to_string();
        crate::agl_bridge::delete_agent(agent.clone()).await?;
        let _ = crate::live::serve("agents.args_set".into(), json!({ "agent": agent, "args": [] })).await;
        Ok(json!({ "ok": true }))
    } else if method == "agents.reload_env" {
        crate::agl_bridge::reload_environment().await;
        Ok(json!({ "ok": true }))
    } else if method == "agents.models" {
        let agent = params["agent"]
            .as_str()
            .ok_or_else(|| anyhow!("agent is required"))?;
        let bin = params["bin"].as_str().map(str::to_string);
        let models = crate::agl_bridge::backend(None).list_models(agent, bin).await?;
        Ok(serde_json::to_value(models)?)
    } else if method == "agents.test" {
        let agent = params["agent"]
            .as_str()
            .ok_or_else(|| anyhow!("agent is required"))?
            .to_string();
        let extra_args: Vec<String> = serde_json::from_value(params["extra_args"].clone()).unwrap_or_default();
        let elapsed = crate::agl_bridge::test_agent(agent, extra_args).await?;
        Ok(json!({ "ok": true, "elapsed_ms": elapsed.as_millis() as u64 }))
    } else if method == "core.update" {
        Ok(serde_json::to_value(crate::server_updater::trigger_update().await?)?)
    } else if method == "usage.snapshot" {
        let enabled: Vec<String> = serde_json::from_value(params["enabled_agents"].clone()).unwrap_or_default();
        let force = params["force"].as_bool().unwrap_or(false);
        let threads: Vec<Thread> = STATE.lock().unwrap().local.values().cloned().collect();
        let snapshot = crate::usage::collect_local_snapshot_with_options(enabled, threads, force).await;
        Ok(serde_json::to_value(snapshot)?)
    } else if method == "projects.logo" {
        // It walks the project's folder: off the socket's thread.
        tokio::task::spawn_blocking(move || project_logo(params))
            .await
            .unwrap_or_else(|err| Err(anyhow!("{err}")))
    } else if matches!(method.as_str(), "files.put" | "ssh.asset") {
        tokio::task::spawn_blocking(move || put_file(params, method == "ssh.asset"))
            .await
            .unwrap_or_else(|err| Err(anyhow!("{err}")))
    } else if method.starts_with("git.") || method.starts_with("terminal.") || method == "threads.delete" {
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
    Ok(match crate::project_logo::logo_png(path) {
        Some(png) => json!({ "png": base64::engine::general_purpose::STANDARD.encode(png) }),
        None => Value::Null,
    })
}

/// `files.put {name, data}`: save a file another device attached to a
/// message for an agent here (`data` is base64); answers with its `{path}`.
fn put_file(params: Value, imported: bool) -> Result<Value> {
    use base64::Engine as _;
    let name = params["name"].as_str().ok_or_else(|| anyhow!("name is required"))?;
    // Only the file's own name: nothing that climbs out of the folder.
    let name = name.rsplit(['/', '\\', ':']).next().unwrap_or("").trim();
    let name = if name.is_empty() || name == "." || name == ".." { "file" } else { name };
    let data = params["data"].as_str().ok_or_else(|| anyhow!("data is required"))?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(data)?;
    let dir = if imported {
        use sha2::Digest as _;
        crate::paths::images().join("imported").join(format!("{:x}", sha2::Sha256::digest(&bytes)))
    } else {
        crate::paths::images().join(uuid::Uuid::new_v4().to_string())
    };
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
            anyhow::ensure!(!thread.is_bot_space() && !state.private.contains(&thread.id), "thread is private to this device");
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
            let stored = {
                let mut state = STATE.lock().unwrap();
                anyhow::ensure!(!state.bot_members.contains(&id), "thread is private to this device");
                state.local.remove(&id)
            };
            // A worktree can exist before the first turn is mirrored.
            if stored.as_ref().is_none_or(|thread| thread.worktree.is_none())
                && let Some((project, worktree)) =
                    serde_json::from_value::<Option<WorktreeCheckout>>(params["checkout"].clone())?
            {
                // Another thread here still works in it.
                let shared = STATE.lock().unwrap().local.values().any(|t| t.worktree.as_ref().is_some_and(|w| w.same(&worktree)));
                match worktree.validate_on_host(&project) {
                    Ok(()) if !shared => worktree.cleanup(),
                    Ok(()) => {}
                    Err(err) => eprintln!("codeany: kept worktree {}: {err}", worktree.path.display()),
                }
            }
            send(Incoming::Delete(id));
            Ok(json!({ "ok": true }))
        }
        "workspaces.list" => Ok(serde_json::to_value(&STATE.lock().unwrap().workspaces)?),
        "bots.list" => {
            let state = STATE.lock().unwrap();
            Ok(json!({ "bots": state.bots, "groups": state.groups }))
        }
        "bots.memory_get" => {
            let id = params["id"].as_str().ok_or_else(|| anyhow!("id is required"))?;
            crate::desktop_core::check_profile_id(id)?;
            let path = crate::bots::memory_path(id);
            let content = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e.into()),
            };
            Ok(json!({ "id": id, "path": path, "content": content }))
        }
        "bots.memory_set" => {
            let id = params["id"].as_str().ok_or_else(|| anyhow!("id is required"))?;
            crate::desktop_core::check_profile_id(id)?;
            let content = params["content"]
                .as_str()
                .ok_or_else(|| anyhow!("content is required"))?;
            let path = crate::bots::memory_path(id);
            std::fs::create_dir_all(crate::paths::bot_profile_dir(id))?;
            agl::config::write_private(&path, content.as_bytes())?;
            Ok(json!({ "id": id, "path": path, "bytes": content.len() }))
        }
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
            let path = params["path"].as_str().ok_or_else(|| anyhow!("path is required"))?;
            let project = std::path::Path::new(path);
            let worktree: Option<Worktree> = serde_json::from_value(params["worktree"].clone())?;
            let branch = params["branch"].as_str();
            let cwd = if let Some(worktree) = worktree {
                worktree.validate_on_host(project).map_err(|err| anyhow!(err))?;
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
        "machine.info" => Ok(json!({
            "name": crate::remote::this_name(),
            "threads": 2,
            "version": env!("CARGO_PKG_VERSION"),
            "self_update": crate::server_updater::can_self_update(),
        })),
        // The folder of a thread with no project, as this device gives its own.
        "threads.dir" => {
            let id = params["id"].as_u64().ok_or_else(|| anyhow!("id is required"))?;
            let dir = crate::paths::thread_dir(id);
            std::fs::create_dir_all(&dir)?;
            Ok(json!({ "path": dir }))
        }
        // ---- Headless persistent terminal layout sync -----------------------
        "terminal.layout.get" => {
            let ws_id = params["workspace"].as_str();
            let store = crate::terminal_model::TerminalWorkspaceStore::load();
            let key = crate::terminal_model::TerminalWorkspaceStore::workspace_key(ws_id);
            let layout = store.workspace(ws_id).cloned().unwrap_or_default();
            Ok(json!({ "workspace": key, "layout": layout }))
        }
        "terminal.layout.put" => {
            let ws_id = params["workspace"].as_str();
            let mut layout: crate::terminal_model::WorkspaceTerminals =
                serde_json::from_value(params["layout"].clone())?;
            layout.ensure_valid();
            let mut store = crate::terminal_model::TerminalWorkspaceStore::load();
            *store.workspace_mut(ws_id) = layout;
            store.save();
            Ok(json!({ "ok": true }))
        }
        other => Err(anyhow!("unknown method '{other}'")),
    }
}

// ---- Mirroring other devices ------------------------------------------------

#[derive(Deserialize)]
struct BotsList {
    #[serde(default)]
    bots: Vec<Bot>,
    #[serde(default)]
    groups: Vec<Group>,
}

async fn poll_bots(machine: &str, backend: &agl_bridge::Backend) {
    match backend.call("bots.list", json!({})).await {
        Ok(value) => {
            STATE.lock().unwrap().bots_unsupported.remove(machine);
            if let Ok(list) = serde_json::from_value::<BotsList>(value) {
                send(Incoming::Bots { machine: machine.to_string(), bots: list.bots, groups: list.groups });
            }
        }
        Err(err) if format!("{err:#}").contains("unknown method") => {
            STATE.lock().unwrap().bots_unsupported.insert(machine.to_string());
        }
        Err(_) => {}
    }
}

async fn poll_tasks(machine: &str, name: &str, backend: &agl_bridge::Backend) {
    if let Ok(value) = backend.call("tasks.list", json!({ "all": true })).await
        && let Ok(tasks) = serde_json::from_value::<Vec<ScheduledTask>>(value)
    {
        send(Incoming::Tasks { machine: machine.to_string(), name: name.to_string(), tasks });
    }
}

/// Ask `machine` for its current scheduled tasks right away (e.g. after creating
/// or editing one from this device).
pub fn refresh_tasks(machine: String, name: String) {
    agl_bridge::runtime().spawn(async move {
        let backend = agl_bridge::backend_for(Some(&machine), SERVICE);
        poll_tasks(&machine, &name, &backend).await;
    });
}

async fn poll_machine_info(machine: &str, backend: &agl_bridge::Backend) {
    let started = std::time::Instant::now();
    if let Ok(info) = backend.call("machine.info", json!({})).await {
        let rtt_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
        let version = info["version"].as_str().filter(|v| !v.is_empty()).map(str::to_string);
        let self_update = info["self_update"].as_bool().unwrap_or(false);
        if self_update {
            crate::peer::mark_server(machine);
        }
        let mut state = STATE.lock().unwrap();
        state.device_meta.insert(machine.to_string(), (version, self_update));
        state.device_rtt.insert(machine.to_string(), rtt_ms.max(1));
    }
}

/// Ask the devices for what lives on them. Nothing of theirs is kept
/// here: their workspaces and bots come with each round, their threads as they
/// change ([`crate::live`]), and all go when the device does.
async fn poll() {
    let deletes = std::mem::take(&mut STATE.lock().unwrap().deletes);
    let mut reachable: HashMap<String, String> = crate::remote::cached_devices()
        .into_iter()
        .filter(|d| !d.is_self && d.usable())
        .map(|d| (d.id.clone(), d.name.clone()))
        .collect();
    // First contact may involve installing the remote package. One
    // unreachable SSH host must not delay the devices already connected.
    static PROBING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
    for server in crate::ssh::servers() {
        let machine = server.machine();
        if server.core {
            reachable.insert(machine.clone(), server.name.clone());
            crate::live::follow(machine.clone());
        } else if !crate::ssh::try_core_due(&server.id) {
            continue;
        }
        if !PROBING.lock().unwrap().insert(machine.clone()) { continue; }
        tokio::spawn(async move {
            let backend = agl_bridge::backend_for(Some(&machine), SERVICE);
            if let Ok(list) = backend.call("workspaces.list", json!({})).await
                && crate::ssh::server_of(&machine).is_some_and(|s| s == server)
            {
                if !server.core {
                    send(Incoming::MoveToServer { machine: machine.clone() });
                } else {
                    let server_name = server.name.clone();
                    if let Ok(list) = serde_json::from_value::<Vec<Workspace>>(list) {
                        send(Incoming::Workspaces { machine: machine.clone(), name: server_name.clone(), list });
                    }
                    poll_bots(&machine, &backend).await;
                    poll_tasks(&machine, &server_name, &backend).await;
                    poll_machine_info(&machine, &backend).await;
                }
            }
            PROBING.lock().unwrap().remove(&machine);
        });
    }
    // A deletion asked for while the device was away waits for it.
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
    for (machine, name) in reachable.into_iter().filter(|(m, _)| !crate::ssh::is_ssh(m)) {
        let backend = agl_bridge::backend_for(Some(&machine), SERVICE);
        // An older CodeAny there has no workspaces to list.
        if let Ok(list) = backend.call("workspaces.list", json!({})).await {
            if let Ok(list) = serde_json::from_value::<Vec<Workspace>>(list) {
                send(Incoming::Workspaces { machine: machine.clone(), name: name.clone(), list });
            }
        }
        poll_bots(&machine, &backend).await;
        poll_tasks(&machine, &name, &backend).await;
        poll_machine_info(&machine, &backend).await;
        // Its threads arrive as they change. One too old to keep their
        // record shows as needing an update, not as copies.
        crate::live::follow(machine);
    }
}

/// Request a remote device's usage & limits snapshot over its `codeany` service.
pub async fn fetch_remote_usage(
    machine: &str,
    device_name: String,
    enabled_agents: Vec<String>,
    force: bool,
) -> Result<crate::usage::DeviceUsageSnapshot> {
    let backend = agl_bridge::backend_for(Some(machine), SERVICE);
    let reply = tokio::time::timeout(
        Duration::from_secs(12),
        backend.call("usage.snapshot", json!({ "enabled_agents": enabled_agents, "force": force })),
    )
    .await
    .map_err(|_| anyhow!("timed out waiting for usage from {device_name}"))??;
    let mut snapshot: crate::usage::DeviceUsageSnapshot = serde_json::from_value(reply)?;
    snapshot.device_id = Some(machine.to_string());
    if snapshot.device_name.is_empty() {
        snapshot.device_name = device_name;
    }
    Ok(snapshot)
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
        base.items.push(ChatItem::TurnEnd { ms: Some(5), at: Some(1), usage: None });

        // Each device has its own message, and the other's reply only.
        let mut here = base.clone();
        here.items.push(ChatItem::User("hi".into()));
        here.items.push(ChatItem::Assistant("hello there".into()));
        here.items.push(ChatItem::TurnEnd { ms: Some(7), at: Some(100), usage: None });
        let mut there = base.clone();
        there.items.push(ChatItem::Assistant("hello there".into()));
        there.items.push(ChatItem::TurnEnd { ms: Some(7), at: Some(100), usage: None });
        there.items.push(ChatItem::User("hello".into()));
        there.updated_at = here.updated_at;

        let (ours, theirs) = (Fingerprint::of(&there), Fingerprint::of(&here));
        assert_eq!(ours.items, theirs.items);
        assert!(!behind(&ours, &theirs));
        assert_ne!(ours.content, theirs.content);

        // The same turns folded in at different moments are the same conversation.
        let mut later = here.clone();
        later.items.pop();
        later.items.push(ChatItem::TurnEnd { ms: Some(7), at: Some(101), usage: None });
        assert_eq!(Fingerprint::of(&later).content, theirs.content);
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

    #[test]
    fn bots_list_serves_only_local_bots_and_groups() {
        let _turn = crate::live::lock_test_feed();
        let local_bot = Bot::new("Local".into(), "🤖".into(), "claude".into(), "edit".into());
        let mut remote_bot = Bot::new("Remote".into(), "🦊".into(), "codex".into(), "edit".into());
        remote_bot.device = Some("dev_other".into());
        let local_group = Group::new("Team".into(), vec![local_bot.id.clone()], None);
        let mut remote_group = Group::new("Other".into(), vec![remote_bot.id.clone()], None);
        remote_group.device = Some("dev_other".into());

        saved_bots(&[local_bot.clone(), remote_bot], &[local_group.clone(), remote_group]);
        let reply = handle("bots.list", json!({})).unwrap();
        let list: BotsList = serde_json::from_value(reply).unwrap();
        assert_eq!(list.bots, vec![local_bot]);
        assert_eq!(list.groups, vec![local_group]);
        saved_bots(&[], &[]);
    }

    #[test]
    fn core_listener_routes_pty_with_service_header() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let sync_url = server_url().await.unwrap();
            let pty_url = sync_url.replace("/sync?", "/pty?");
            let (mut ws, resp) = tokio_tungstenite::connect_async(&pty_url).await.unwrap();
            assert_eq!(
                resp.headers().get("x-codeany-service").and_then(|v| v.to_str().ok()),
                Some("pty")
            );
            ws.send(Message::Text(json!({ "list": true }).to_string().into())).await.unwrap();
            let Some(Ok(Message::Text(reply))) = ws.next().await else {
                panic!("expected pty_host list reply");
            };
            let v: Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(v["ok"], json!(true));
            assert!(v["sessions"].is_array());
        });
    }
}
