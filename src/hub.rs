//! What every main window shares: the threads and settings (`Store`), the
//! agl sessions driving turns, the messages waiting to be sent, and the
//! account's other devices. One per app; each window's `AgentPanel` is a
//! view of it, showing a workspace of its own.

use std::{
    cell::{Ref, RefCell, RefMut},
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
};

use agl::protocol::{AgentEvent, AgentInfo, BackgroundTask};
use futures::StreamExt as _;

use crate::rt::{self, Cx, Task};
use crate::{
    agl_bridge::{self, SessionOptions},
    git,
    i18n::{t, tf},
    live, remote,
    tasks::{self, RunStatus, ScheduledTask, Target},
    threads::{ChatItem, Store, Thread, UserMessage, Worktree, delete_thread_files},
};

/// How often the account's other machines are looked up while signed in.
const HOSTS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

/// How long changes here gather before the other devices are told.
const PUBLISH_DELAY: std::time::Duration = std::time::Duration::from_millis(100);

/// Ask `machine` to act on one of its threads, without waiting.
fn ask_owner(machine: String, method: &'static str, params: serde_json::Value) {
    agl_bridge::runtime().spawn(async move {
        if let Err(err) = live::ask(machine, method, params).await {
            eprintln!("codeany: {method} on another device failed: {err}");
        }
    });
}

/// How often scheduled tasks are checked for one that is due.
const TASKS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);
/// A run with no end after this long is given up on, so its task runs again.
const TASK_RUN_TIMEOUT_SECS: i64 = 24 * 60 * 60;

/// A thread's live agl session, for its current agent.
pub(crate) struct Session {
    pub id: String,
    pub agent: String,
    /// The nex device the session runs on; `None` is this machine.
    pub machine: Option<String>,
    pub features: Vec<String>,
    _events: Task<()>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) enum PromptState {
    Waiting,
    Sending,
    Accepted { queued: bool },
    Failed(String),
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PendingPrompt {
    pub turn_id: String,
    pub message: UserMessage,
    pub state: PromptState,
}

impl PendingPrompt {
    pub fn new(message: UserMessage) -> Self {
        Self { turn_id: uuid::Uuid::new_v4().to_string(), message, state: PromptState::Waiting }
    }

    pub fn is_submitted(&self) -> bool {
        matches!(self.state, PromptState::Sending | PromptState::Accepted { .. })
    }

    /// As another device is told about it.
    fn to_live(&self) -> live::Pending {
        let (state, error) = match &self.state {
            PromptState::Waiting => ("waiting", None),
            PromptState::Sending => ("sending", None),
            PromptState::Accepted { queued: false } => ("accepted", None),
            PromptState::Accepted { queued: true } => ("queued", None),
            PromptState::Failed(err) => ("failed", Some(err.clone())),
        };
        live::Pending { turn_id: self.turn_id.clone(), message: self.message.clone(), state: state.into(), error }
    }

    fn from_live(pending: &live::Pending) -> Self {
        let state = match pending.state.as_str() {
            "sending" => PromptState::Sending,
            "accepted" => PromptState::Accepted { queued: false },
            "queued" => PromptState::Accepted { queued: true },
            "failed" => PromptState::Failed(pending.error.clone().unwrap_or_default()),
            _ => PromptState::Waiting,
        };
        Self { turn_id: pending.turn_id.clone(), message: pending.message.clone(), state }
    }
}

/// What a window shows, for the others to know.
#[derive(Clone)]
pub(crate) struct View {
    /// The window and its panel, as the app knows them (the engine does not).
    pub handle: Rc<dyn std::any::Any>,
    pub workspace: Option<String>,
    pub active: Option<u64>,
    /// The order windows opened in, to open them again in it.
    order: u64,
}

impl View {
    pub fn new(handle: Rc<dyn std::any::Any>, workspace: Option<String>) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let order = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self { handle, workspace, active: None, order }
    }
}

/// Set as CodeAny quits: the windows closing then are the ones to reopen.
static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn quitting() {
    QUITTING.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The windows show again (CodeAny ran without them): they are remembered
/// as they open and close from now on.
pub fn showing() {
    QUITTING.store(false, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) struct Shared {
    pub store: Store,
    pub sessions: HashMap<u64, Session>,
    pub running: HashSet<u64>,
    /// Only the first pending prompt can be submitted to agl. The others
    /// wait here so they can be removed or explicitly steered.
    pub pending_prompts: HashMap<u64, VecDeque<PendingPrompt>>,
    /// Threads that finished a turn while no window showed them, until opened.
    pub unread: HashSet<u64>,
    /// A transient note on the "Working…" line: retries, stalls.
    pub notes: HashMap<u64, String>,
    /// The account's other machines that share their agents.
    pub hosts: Vec<remote::Device>,
    /// Detected agents, by machine.
    pub agents_cache: HashMap<Option<String>, Result<Vec<AgentInfo>, String>>,
    detecting: HashSet<Option<String>>,
    /// Each window's agent panel and what it shows.
    /// By the panel's entity id.
    pub views: HashMap<u64, View>,
    /// The turns scheduled tasks are waiting on, by turn id: the task and
    /// the thread it runs in.
    task_runs: HashMap<String, (String, u64)>,
    /// The record of each task's run under way, by task id.
    task_rows: HashMap<String, i64>,
    /// Messages another device (or the phone) sent into a thread's session,
    /// by thread and turn id: added to the transcript when their turn starts,
    /// so every copy of the thread has them, not only the sender's.
    foreign_prompts: HashMap<u64, HashMap<String, UserMessage>>,
    /// Another device's threads: the messages waiting there, as it says.
    remote_pending: HashMap<u64, Vec<live::Pending>>,
    /// Another device's threads: messages sent from here it has not taken
    /// yet (on their way, or failed to get there).
    outbox: HashMap<u64, Vec<PendingPrompt>>,
    /// Another device's threads whose running turn takes more messages.
    pub(crate) remote_steer: HashSet<u64>,
    /// Each thread's background tasks, as its agent last reported them
    /// (here, or through its owner).
    pub tasks: HashMap<u64, Vec<BackgroundTask>>,
    /// Ended tasks are shown until the next message: when it was sent.
    pub(crate) tasks_seen_at: HashMap<u64, u64>,
    /// This device's threads: the turns that ended last, for the devices
    /// that sent them.
    recent_ends: HashMap<u64, VecDeque<live::Ended>>,
}

impl Shared {
    pub(crate) fn new(store: Store) -> Self {
        Self {
            store,
            sessions: HashMap::new(),
            running: HashSet::new(),
            pending_prompts: HashMap::new(),
            unread: HashSet::new(),
            notes: HashMap::new(),
            hosts: Vec::new(),
            agents_cache: HashMap::new(),
            detecting: HashSet::new(),
            views: HashMap::new(),
            task_runs: HashMap::new(),
            task_rows: HashMap::new(),
            foreign_prompts: HashMap::new(),
            remote_pending: HashMap::new(),
            outbox: HashMap::new(),
            remote_steer: HashSet::new(),
            tasks: HashMap::new(),
            tasks_seen_at: HashMap::new(),
            recent_ends: HashMap::new(),
        }
    }

    pub fn thread(&self, id: u64) -> Option<&Thread> {
        self.store.threads.iter().find(|t| t.id == id)
    }

    pub fn thread_mut(&mut self, id: u64) -> Option<&mut Thread> {
        self.store.threads.iter_mut().find(|t| t.id == id)
    }

    /// The thread's live agl session for its current agent, if open.
    pub fn live_agl_session(&self, id: u64) -> Option<&Session> {
        let thread = self.thread(id)?;
        self.sessions.get(&id).filter(|s| s.agent == thread.agent && s.machine == thread.machine)
    }

    pub fn can_steer(&self, id: u64) -> bool {
        self.running.contains(&id)
            && (self.remote_steer.contains(&id)
                || self.live_agl_session(id).is_some_and(|s| s.features.iter().any(|f| f == "steer")))
    }

    /// The device that keeps thread `id`'s record when it is another one
    /// (that device acts on it; this one only asks, and while it is out of
    /// reach the request fails). Legacy SSH records remain local until imported.
    pub fn remote_owner(&self, id: u64) -> Option<String> {
        self.thread(id)?.machine.clone().filter(|m| !crate::ssh::is_ssh(m) || crate::ssh::keeps_own(m))
    }

    /// The queue shown for another device's thread: what it has, then what
    /// is on its way there from here.
    fn rebuild_pending(&mut self, id: u64) {
        let mut queue: VecDeque<PendingPrompt> =
            self.remote_pending.get(&id).map(|list| list.iter().map(PendingPrompt::from_live).collect()).unwrap_or_default();
        for prompt in self.outbox.get(&id).into_iter().flatten() {
            if !queue.iter().any(|p| p.turn_id == prompt.turn_id) {
                queue.push_back(prompt.clone());
            }
        }
        if queue.is_empty() {
            self.pending_prompts.remove(&id);
        } else {
            self.pending_prompts.insert(id, queue);
        }
    }

    /// What this device's thread `id` is doing, for the other devices.
    fn live_of(&self, id: u64) -> live::Live {
        live::Live {
            running: self.running.contains(&id),
            note: self.notes.get(&id).cloned(),
            steer: self.can_steer(id),
            pending: self.pending_prompts.get(&id).map(|q| q.iter().map(PendingPrompt::to_live).collect()).unwrap_or_default(),
            ended: self.recent_ends.get(&id).map(|e| e.iter().cloned().collect()).unwrap_or_default(),
            tasks: self.tasks.get(&id).cloned().unwrap_or_default(),
        }
    }

    /// Thread `id`'s background tasks to show: those running, then those
    /// that ended since its last message was sent here.
    pub fn shown_tasks(&self, id: u64) -> Vec<&BackgroundTask> {
        let since = self.tasks_seen_at.get(&id).copied().unwrap_or(0);
        self.tasks
            .get(&id)
            .map(|tasks| tasks.iter().filter(|t| t.running() || t.ended_at.unwrap_or(0) > since).collect())
            .unwrap_or_default()
    }

    /// Whether thread `id` has a background task running.
    pub fn has_running_task(&self, id: u64) -> bool {
        self.tasks.get(&id).is_some_and(|tasks| tasks.iter().any(BackgroundTask::running))
    }

    fn record_end(&mut self, id: u64, turn_id: &str, error: Option<String>) {
        // TurnEnded may append an error and delimiter after this event.
        // The preceding items include the agent reply for this turn.
        let items_end = self.thread(id).map(|t|t.items.len());
        let ends = self.recent_ends.entry(id).or_default();
        ends.push_back(live::Ended { turn_id: turn_id.to_string(), error, items_end });
        while ends.len() > live::KEPT_ENDS {
            ends.pop_front();
        }
    }

    pub fn is_busy(&self, id: u64) -> bool {
        self.running.contains(&id)
            || self.pending_prompts.get(&id).and_then(VecDeque::front).is_some_and(PendingPrompt::is_submitted)
    }

    /// Whether some window shows thread `id`.
    pub fn is_shown(&self, id: u64) -> bool {
        self.views.values().any(|v| v.active == Some(id))
    }

    /// The window showing workspace `id`, other than panel `except`'s.
    pub fn view_of(&self, workspace: &str, except: u64) -> Option<View> {
        self.views
            .iter()
            .find(|(panel, v)| **panel != except && v.workspace.as_deref() == Some(workspace))
            .map(|(_, v)| v.clone())
    }

    /// Whether `machine` can run a conversation now: its connection is up,
    /// or the device list says it is reachable.
    pub fn machine_online(&self, machine: &str) -> bool {
        agl_bridge::is_connected(machine) || self.hosts.iter().any(|h| h.id == machine && h.usable())
    }

    /// Whether `machine` is no longer one of the account's devices or
    /// paired devices (an old route to one), so what came through it is
    /// left over. A server reached over SSH is kept here alone, never gone.
    pub fn machine_gone(&self, machine: &str) -> bool {
        !crate::ssh::is_ssh(machine)
            && !agl_bridge::is_connected(machine)
            && !self.hosts.iter().any(|h| h.id == machine)
            && !crate::remote::cached_devices().iter().any(|d| d.id == machine)
    }

    /// Once no thread is left on gone route `machine`, the workspaces made
    /// here to show its threads go too.
    /// Whether any went. The caller switches the migrating thread first.
    fn drop_route(&mut self, machine: &str) -> bool {
        if self.store.threads.iter().any(|t| t.machine.as_deref() == Some(machine)) {
            return false;
        }
        let before = self.store.workspaces.len();
        self.store.workspaces.retain(|w| w.device.as_deref() != Some(machine));
        self.store.workspaces.len() != before
    }

    /// A machine's name: as the relay lists it, else as it was when a
    /// thread started there.
    pub fn machine_name(&self, id: &str, fallback: Option<&str>) -> String {
        self.hosts
            .iter()
            .find(|h| h.id == id)
            .map(|h| h.name.clone())
            .or_else(|| fallback.map(str::to_string))
            .or_else(|| Some(remote::name_of(id)).filter(|name| name != id))
            .unwrap_or_else(|| "another machine".into())
    }

    /// Forget the panels of windows that closed (an editor window can keep
    /// its main window's panel alive).
    pub fn prune(&mut self, alive: impl Fn(&View) -> bool) {
        let before = self.views.len();
        self.views.retain(|_, v| alive(v));
        if self.views.len() != before {
            self.save_windows();
        }
    }

    /// Remember which workspaces the windows show, to open them next time.
    pub fn save_windows(&mut self) {
        if QUITTING.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let mut views: Vec<&View> = self.views.values().collect();
        views.sort_by_key(|v| v.order);
        let mut windows: Vec<String> = Vec::new();
        for id in views.into_iter().filter_map(|v| v.workspace.clone()) {
            if !windows.contains(&id) {
                windows.push(id);
            }
        }
        if windows != self.store.windows {
            self.store.windows = windows;
            self.store.save();
        }
    }

    /// The workspaces the windows of the last run showed, still here.
    pub fn windows_to_restore(&self) -> Vec<String> {
        self.store.windows.iter().filter(|id| self.store.workspaces.iter().any(|w| &w.id == *id)).cloned().collect()
    }

    /// A workspace no window shows, the one used last first.
    pub fn free_workspace(&self) -> Option<String> {
        let free = |id: &String| !self.views.values().any(|v| v.workspace.as_ref() == Some(id));
        self.store
            .active_workspace
            .clone()
            .filter(free)
            .or_else(|| self.store.workspaces.iter().map(|w| w.id.clone()).find(free))
    }

    fn take_pending_prompt(&mut self, id: u64, turn_id: &str) -> Option<PendingPrompt> {
        let prompts = self.pending_prompts.get_mut(&id)?;
        prompts.front().filter(|prompt| prompt.turn_id == turn_id)?;
        let pending = prompts.pop_front();
        if prompts.is_empty() {
            self.pending_prompts.remove(&id);
        }
        pending
    }

    /// Close the record of task `id`'s run under way with how the task
    /// says it went.
    fn close_task_row(&mut self, id: &str) {
        let Some(row) = self.task_rows.remove(id) else { return };
        if let Some(task) = self.store.tasks.iter().find(|task| task.id == id) {
            self.store.finish_task_run(row, task.last_status, task.last_error.as_deref(), task.last_thread);
        }
    }

    /// Whether turn `turn_id` of thread `id` is a message sent from here.
    fn is_own_turn(&self, id: u64, turn_id: &str) -> bool {
        self.pending_prompts.get(&id).is_some_and(|prompts| prompts.iter().any(|p| p.turn_id == turn_id))
    }

    /// The message of a turn another device started, once it starts.
    fn take_foreign_prompt(&mut self, id: u64, turn_id: &str) -> Option<UserMessage> {
        let prompts = self.foreign_prompts.get_mut(&id)?;
        let message = prompts.remove(turn_id);
        if prompts.is_empty() {
            self.foreign_prompts.remove(&id);
        }
        message
    }

    pub fn pending_prompt_mut(&mut self, id: u64, turn_id: &str) -> Option<&mut PendingPrompt> {
        self.pending_prompts.get_mut(&id)?.front_mut().filter(|p| p.turn_id == turn_id)
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum HubEvent {
    /// A turn ended.
    TurnFinished,
    /// Thread `id` is gone.
    ThreadRemoved(u64),
    /// Thread `id` grew (a reply streams in, another device wrote it).
    ThreadChanged(u64),
    /// The agents of a machine were detected.
    AgentsDetected(Option<String>),
    /// The agents turned on in Settings changed.
    AgentsChanged,
    /// A workspace was deleted.
    WorkspacesChanged,
    /// A scheduled task was added, changed, removed, or ran.
    TasksChanged,
}

impl Engine {
    /// Tell every window.
    pub fn announce(&mut self, event: HubEvent, cx: &mut Cx<Self>) {
        cx.emit(event);
        cx.notify();
    }
}

/// What runs the threads: one per process, with or without a window
/// (see [`crate::rt`]). The app shows it through [`crate::hub_view::Hub`].
pub struct Engine {
    shared: Rc<RefCell<Shared>>,
    /// A publish to the other devices is due shortly.
    publishing: bool,
    migrating_servers: HashSet<String>,
}

impl rt::Entity for Engine {
    type Event = HubEvent;
}

/// Start the engine: `spawner` runs its tasks on this thread, `sink` hears
/// what it says.
pub fn start(spawner: rt::Spawner, sink: impl Fn(rt::Signal<HubEvent>) + 'static) -> rt::Model<Engine> {
    let model = rt::Model::new(spawner, sink, Engine::new);
    // The other devices see this one's threads as they change, and as they
    // are now from the start.
    model.after_notify(|this, cx| this.schedule_publish(cx));
    model.update(|this, cx| {
        crate::sync::saved_workspaces(&this.s().store.workspaces);
        this.schedule_publish(cx);
    });
    model
}

#[cfg(feature = "app")]
pub use crate::hub_view::{Hub, hub};

/// The biggest file sent along with a message to another device.
const MAX_UPLOAD: u64 = 25 * 1024 * 1024;

/// Copy attachments to `machine`; the paths of the copies there.
async fn upload_attachments(machine: &str, paths: &[std::path::PathBuf]) -> Result<Vec<std::path::PathBuf>, String> {
    use base64::Engine as _;
    let mut uploaded = Vec::with_capacity(paths.len());
    for path in paths {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let too_big = std::fs::metadata(path).map(|m| m.len() > MAX_UPLOAD).unwrap_or(false);
        if too_big {
            return Err(tf("{name} is too large to send to another device (25 MB at most)", &[("name", name)]));
        }
        // A server with no CodeAny to take the file: it goes over SSH.
        if crate::ssh::is_ssh(machine) && !crate::ssh::keeps_own(machine) {
            let remote = crate::ssh::upload(machine, path)
                .await
                .map_err(|err| format!("{}: {err:#}", t("Could not send the attachment to the other device")))?;
            uploaded.push(remote);
            continue;
        }
        let bytes = std::fs::read(path).map_err(|err| format!("{}: {err}", path.display()))?;
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        let reply = agl_bridge::backend_for(Some(machine), crate::sync::SERVICE)
            .call("files.put", serde_json::json!({ "name": name, "data": data }))
            .await
            .map_err(|err| format!("{}: {err:#}", t("Could not send the attachment to the other device")))?;
        let remote = reply["path"].as_str().ok_or_else(|| t("Could not send the attachment to the other device").to_string())?;
        uploaded.push(std::path::PathBuf::from(remote));
    }
    Ok(uploaded)
}

/// Every machine agents can run on besides this one: the user's devices
/// (as last listed, when the relay does not answer) and the servers reached
/// over SSH.
async fn other_machines() -> Vec<remote::Device> {
    let mut machines = remote::devices().await.unwrap_or_else(|_| remote::cached_devices());
    machines.extend(crate::ssh::devices());
    machines
}

pub fn delete_pasted_images(images: &[std::path::PathBuf]) {
    let dir = crate::paths::images();
    for path in images {
        if path.starts_with(&dir) {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Engine {
    fn new(cx: &mut Cx<Self>) -> Self {
        let mut store = Store::load();
        // Everything from before workspaces lands in one.
        store.ensure_workspaces(&remote::this_name());
        store.machine = store.active_workspace().and_then(|w| w.device.clone());
        // Tabs of threads deleted or settled since are gone.
        let live: HashSet<u64> = store.threads.iter().filter(|t| !t.settled).map(|t| t.id).collect();
        for set in &mut store.tabs {
            set.retain_threads(|id| live.contains(&id));
        }
        // And tabs that strayed into another workspace's row go too.
        store.drop_foreign_tabs();

        // Threads written here by other devices, and theirs to mirror.
        let mut inbox = crate::sync::start(&store.threads);
        cx.spawn(async move |this, cx| {
            while let Some(incoming) = inbox.next().await {
                if this.update(cx, |this, cx| this.apply_incoming(incoming, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        // A run CodeAny quit in the middle of never reports how it ended.
        let mut interrupted = false;
        let mut interrupted_ids = Vec::new();
        for task in store.tasks.iter_mut().filter(|task| task.last_status == RunStatus::Running) {
            task.last_status = RunStatus::Failed;
            task.last_error = Some(t("CodeAny quit before the run finished.").into());
            interrupted_ids.push(task.id.clone());
            interrupted = true;
        }
        for id in &interrupted_ids {
            store.fail_open_task_runs(id, t("CodeAny quit before the run finished."));
        }
        if interrupted {
            store.save();
        }
        cx.spawn(async move |this, cx| {
            loop {
                rt::sleep(TASKS_INTERVAL).await;
                if this.update(cx, |this, cx| this.run_due_tasks(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        // The account's other machines come online and go.
        cx.spawn(async move |this, cx| {
            loop {
                let hosts = other_machines().await;
                let alive = this.update(cx, |this, cx| {
                    this.set_hosts(hosts, cx);
                    this.sweep_unpaired_routes(cx);
                });
                if alive.is_err() {
                    break;
                }
                rt::sleep(HOSTS_INTERVAL).await;
            }
        })
        .detach();

        Self {
            shared: Rc::new(RefCell::new(Shared::new(store))),
            publishing: false,
            migrating_servers: HashSet::new(),
        }
    }

    /// The state the windows read; borrow it briefly, and never across a
    /// call that may change it.
    pub(crate) fn shared(&self) -> Rc<RefCell<Shared>> {
        self.shared.clone()
    }

    fn s(&self) -> Ref<'_, Shared> {
        self.shared.borrow()
    }

    fn sm(&self) -> RefMut<'_, Shared> {
        self.shared.borrow_mut()
    }

    // ---- Machines -----------------------------------------------------------

    fn set_hosts(&mut self, hosts: Vec<remote::Device>, cx: &mut Cx<Self>) {
        let hosts: Vec<_> = hosts.into_iter().filter(|d| !d.is_self && d.shares).collect();
        let ids = |list: &[remote::Device]| list.iter().map(|h| (h.id.clone(), h.name.clone(), h.usable())).collect::<Vec<_>>();
        if ids(&hosts) == ids(&self.s().hosts) {
            return;
        }
        // A machine that came back may list its agents now.
        let retry: Vec<String> = {
            let s = self.s();
            hosts
                .iter()
                .filter(|h| h.usable() && matches!(s.agents_cache.get(&Some(h.id.clone())), Some(Err(_))))
                .map(|h| h.id.clone())
                .collect()
        };
        self.sm().hosts = hosts;
        for machine in retry {
            self.sm().agents_cache.remove(&Some(machine.clone()));
            self.detect_agents(Some(machine), cx);
        }
        cx.notify();
    }

    /// What is left on a direct link to a device no longer paired: the
    /// threads that came through it were taken over by the device's current
    /// route (see `Incoming::Mirror`), except empty ones, which a device
    /// never lists; those go, and then the workspaces made to show them.
    /// Only unpaired links: a paired one may be the only way in while the
    /// relay is down, and an account device may just be away.
    fn sweep_unpaired_routes(&mut self, cx: &mut Cx<Self>) {
        let paired: HashSet<String> = crate::peer::peers().iter().map(|p| p.id()).collect();
        let gone = |machine: &str| {
            machine.starts_with("peer:") && !paired.contains(machine) && !agl_bridge::is_connected(machine)
        };
        let empty: Vec<u64> = {
            let s = self.s();
            s.store
                .threads
                .iter()
                .filter(|t| t.items.is_empty() && t.machine.as_deref().is_some_and(&gone) && !s.is_busy(t.id))
                .map(|t| t.id)
                .collect()
        };
        for id in empty {
            self.remove_thread(id, false, cx);
        }
        let mut s = self.sm();
        let before = s.store.workspaces.len();
        let threads: HashSet<String> = s.store.threads.iter().filter_map(|t| t.machine.clone()).collect();
        s.store
            .workspaces
            .retain(|w| w.device.as_deref().is_none_or(|machine| !gone(machine) || threads.contains(machine)));
        if s.store.workspaces.len() != before {
            s.store.ensure_workspaces(&remote::this_name());
            s.store.save();
            drop(s);
            self.announce(HubEvent::WorkspacesChanged, cx);
            cx.notify();
        }
    }

    /// Look the account's machines up now, e.g. right after signing in.
    pub fn refresh_hosts(&mut self, cx: &mut Cx<Self>) {
        cx.spawn(async move |this, cx| {
            let hosts = other_machines().await;
            this.update(cx, |this, cx| this.set_hosts(hosts, cx)).ok();
        })
        .detach();
    }

    /// Detect `machine`'s agents (again); `AgentsDetected` tells when done.
    pub fn detect_agents(&mut self, machine: Option<String>, cx: &mut Cx<Self>) {
        if !self.sm().detecting.insert(machine.clone()) {
            return;
        }
        let detect = agl_bridge::backend(machine.as_deref()).detect();
        cx.spawn(async move |this, cx| {
            let agents = detect.await.map_err(|err| format!("{err:#}"));
            this.update(cx, |this, cx| {
                {
                    let mut s = this.sm();
                    s.detecting.remove(&machine);
                    s.agents_cache.insert(machine.clone(), agents);
                }
                cx.emit(HubEvent::AgentsDetected(machine));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- Turns --------------------------------------------------------------

    /// Queue `message` on thread `id` and send it when the agent can take
    /// it; the id of the turn it will be.
    pub fn enqueue(&mut self, id: u64, message: UserMessage, cx: &mut Cx<Self>) -> String {
        // Tasks that ended before this message have been seen.
        self.sm().tasks_seen_at.insert(id, agl::protocol::now_ms());
        let owner = self.s().remote_owner(id);
        if let Some(machine) = owner {
            return self.enqueue_remote(id, machine, message, cx);
        }
        let pending = PendingPrompt::new(message);
        let turn_id = pending.turn_id.clone();
        self.sm().pending_prompts.entry(id).or_default().push_back(pending);
        self.dispatch_prompt(id, false, cx);
        self.s().store.save();
        turn_id
    }

    /// Open the thread's agl session and subscribe to it; the session id.
    fn open_session(&mut self, id: u64, cx: &mut Cx<Self>) -> Task<Result<String, String>> {
        let s = self.s();
        let Some(thread) = s.thread(id) else {
            return Task::ready(Err("thread is gone".into()));
        };
        let machine = thread.machine.clone();
        let agent = thread.agent.clone();
        let name = thread.session_name();
        // Another device's thread with no project works in a folder of its own
        // there, as one here does; a device too old to make one uses its home.
        let remote_dir = thread.machine.clone().filter(|_| thread.project.is_none()).map(|machine| {
            async move {
                // A server has no CodeAny to ask: the folder is made through agl.
                if crate::ssh::is_ssh(&machine) {
                    return crate::ssh::thread_dir(&machine, id).await.map(|path| serde_json::json!({ "path": path }));
                }
                agl_bridge::backend_for(Some(&machine), "codeany").call("threads.dir", serde_json::json!({ "id": id })).await
            }
        });
        let mut opts = SessionOptions {
            agent: thread.agent.clone(),
            cwd: thread.cwd(),
            model: thread.model.clone(),
            effort: thread.effort.clone(),
            access: thread.access.clone(),
            resume: thread.native_ids.get(&thread.agent).cloned(),
            // Only this machine's agents take the arguments set here.
            extra_args: if thread.machine.is_none() {
                s.store.agent_args.get(&thread.agent).cloned().unwrap_or_default()
            } else {
                Vec::new()
            },
        };
        let worktree = thread.worktree.clone();
        let branch = thread.start_branch.clone();
        let project = thread.project.clone();
        drop(s);
        cx.spawn(async move |this, cx| {
            if let Some(project) = project.filter(|_| worktree.is_some() || branch.is_some()) {
                if let Some(machine) = machine.as_deref() {
                    let checkout = agl_bridge::backend_for(Some(machine), crate::sync::SERVICE)
                        .call("git.prepare", serde_json::json!({
                            "id": id, "path": project, "worktree": worktree, "branch": branch,
                        }))
                        .await
                        .map_err(|err| format!("{err:#}"))?;
                    let cwd = checkout["cwd"].as_str().ok_or("The device did not return a checkout path")?;
                    opts.cwd = Some(cwd.into());
                } else {
                    let worktree = worktree.clone();
                    let branch = branch.clone();
                    let project = project.clone();
                    rt::blocking(move || {
                        if let Some(worktree) = worktree {
                            worktree.prepare(branch.as_deref())?;
                        } else if let Some(branch) = branch {
                            git::switch_branch(&project, &branch)?;
                        }
                        Ok::<_, String>(())
                    })
                    .await?;
                }
                let exists = this.update(cx, |this, cx| {
                    let mut state = this.sm();
                    let Some(thread) = state.thread_mut(id) else { return false };
                    if machine.is_some()
                        && let Some(worktree) = &mut thread.worktree
                        && worktree.checkout_dir != opts.cwd
                    {
                        worktree.checkout_dir.clone_from(&opts.cwd);
                        state.store.save();
                    }
                    cx.notify();
                    true
                }).map_err(|_| "the app is closing".to_string())?;
                if !exists {
                    // Deletion can arrive while checkout is still in flight.
                    if let Some(worktree) = worktree {
                        if let Some(machine) = machine.as_deref() {
                            crate::sync::deleted(machine, id, Some((project, worktree)));
                        } else {
                            drop(rt::blocking(move || worktree.cleanup()));
                        }
                    }
                    return Err("thread is gone".into());
                }
            }
            if let Some(dir) = remote_dir {
                if let Ok(reply) = dir.await {
                    opts.cwd = reply["path"].as_str().map(std::path::PathBuf::from);
                }
            }
            let meta = agl_bridge::backend(machine.as_deref())
                .open_session(name, opts)
                .await
                .map_err(|err| format!("{err:#}"))?;
            this.update(cx, |this, cx| {
                if this.s().thread(id).is_none() {
                    agl_bridge::backend(machine.as_deref()).close(meta.id);
                    return Err("thread is gone".into());
                }
                let mut events = agl_bridge::backend(machine.as_deref()).subscribe(meta.id.clone());
                let task = cx.spawn(async move |this, cx| {
                    while let Some(event) = events.next().await {
                        if this.update(cx, |this, cx| this.apply_event(id, event, cx)).is_err() {
                            break;
                        }
                    }
                });
                this.sm().sessions.insert(
                    id,
                    Session { id: meta.id.clone(), agent, machine, features: meta.features, _events: task },
                );
                Ok(meta.id)
            })
            .map_err(|_| "the app is closing".to_string())?
        })
    }

    pub fn dispatch_prompt(&mut self, id: u64, steer: bool, cx: &mut Cx<Self>) {
        // Its owner sends what waits there; steering is asked of it.
        let owner = self.s().remote_owner(id);
        if let Some(machine) = owner {
            if steer {
                ask_owner(machine, "threads.dispatch", serde_json::json!({ "id": id, "steer": true }));
            }
            return;
        }
        let mut s = self.sm();
        let running = s.running.contains(&id);
        if running && !(steer && s.can_steer(id)) {
            return;
        }
        let context = match s.thread(id) {
            Some(thread) if !running => thread.handoff_context().unwrap_or_default(),
            Some(_) => String::new(),
            None => return,
        };
        let machine = s.thread(id).and_then(|t| t.machine.clone());
        let session = s.live_agl_session(id).map(|s| s.id.clone());
        // A new session here learns about the other devices and the command
        // that reaches them.
        let briefing = if machine.is_none() && session.is_none() && !running {
            // The command reaches CodeAny on a device, which a server has not.
            let names: Vec<String> = s.hosts.iter().filter(|h| !h.ssh).map(|h| h.name.clone()).collect();
            crate::device_cli::briefing(id, &names).unwrap_or_default()
        } else {
            String::new()
        };
        let Some(pending) = s.pending_prompts.get_mut(&id).and_then(VecDeque::front_mut) else {
            return;
        };
        if !matches!(pending.state, PromptState::Waiting) {
            return;
        }
        let turn_id = pending.turn_id.clone();
        let mut message = pending.message.clone();
        let prefix = briefing + &context;
        pending.state = PromptState::Sending;
        drop(s);
        let open = session.map_or_else(|| self.open_session(id, cx), |session| Task::ready(Ok(session)));
        let mode = if running { "steer" } else { "queue" };
        cx.spawn(async move |this, cx| {
            // An agent on another device cannot open files from this one:
            // copy them over first and point it at the copies.
            let uploaded = match machine.as_deref() {
                Some(machine) if !message.images.is_empty() => {
                    upload_attachments(machine, &message.images).await.map(|paths| message.images = paths)
                }
                _ => Ok(()),
            };
            let result = match (uploaded, open.await) {
                (Err(err), _) | (_, Err(err)) => Err(err),
                (Ok(()), Ok(session_id)) => agl_bridge::backend(machine.as_deref())
                    .prompt(&session_id, &turn_id, prefix + &message.prompt(), mode)
                    .await
                    .map_err(|err| format!("{err:#}")),
            };
            if let Err(err) = result {
                this.update(cx, |this, cx| {
                    if let Some(pending) = this.sm().pending_prompt_mut(id, &turn_id)
                        && matches!(pending.state, PromptState::Sending)
                    {
                        pending.state = PromptState::Failed(err.clone());
                    }
                    this.finish_task_run(&turn_id, Some(err), cx);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
        cx.notify();
    }

    // ---- Another device's threads -------------------------------------------

    /// Queue `message` on thread `id`, which `machine` keeps: it is sent
    /// there, and shows here as that device has it.
    fn enqueue_remote(&mut self, id: u64, machine: String, message: UserMessage, cx: &mut Cx<Self>) -> String {
        let pending = PendingPrompt::new(message);
        let turn_id = pending.turn_id.clone();
        {
            let mut s = self.sm();
            s.outbox.entry(id).or_default().push(pending);
            s.rebuild_pending(id);
        }
        self.send_remote(id, machine, turn_id.clone(), cx);
        self.s().store.save();
        turn_id
    }

    /// Send the message `turn_id` waiting here to `machine`.
    fn send_remote(&mut self, id: u64, machine: String, turn_id: String, cx: &mut Cx<Self>) {
        let (thread, message) = {
            let mut s = self.sm();
            let Some(mut thread) = s.thread(id).map(Thread::meta_clone) else { return };
            thread.machine = None;
            thread.machine_name = None;
            let Some(prompt) = s.outbox.get_mut(&id).and_then(|o| o.iter_mut().find(|p| p.turn_id == turn_id)) else {
                return;
            };
            prompt.state = PromptState::Sending;
            let message = prompt.message.clone();
            s.rebuild_pending(id);
            (thread, message)
        };
        cx.spawn(async move |this, cx| {
            let mut message = message;
            let mut result = Ok(serde_json::Value::Null);
            if !message.images.is_empty() {
                match upload_attachments(&machine, &message.images).await {
                    Ok(paths) => message.images = paths,
                    Err(err) => result = Err(err),
                }
            }
            if result.is_ok() {
                let params = serde_json::json!({ "thread": thread, "turn_id": turn_id, "message": message });
                result = live::ask(machine.clone(), "threads.prompt", params).await;
            }
            this.update(cx, |this, cx| {
                let mut s = this.sm();
                let error = match result {
                    Ok(reply) => {
                        // What the owner queues now, until it says more.
                        if let Ok(live) = serde_json::from_value::<live::Live>(reply["live"].clone()) {
                            s.remote_pending.insert(id, live.pending);
                        }
                        if let Some(outbox) = s.outbox.get_mut(&id) {
                            outbox.retain(|p| p.turn_id != turn_id);
                            if outbox.is_empty() {
                                s.outbox.remove(&id);
                            }
                        }
                        None
                    }
                    Err(err) => {
                        if let Some(prompt) = s.outbox.get_mut(&id).and_then(|o| o.iter_mut().find(|p| p.turn_id == turn_id)) {
                            prompt.state = PromptState::Failed(err.clone());
                        }
                        Some(err)
                    }
                };
                s.rebuild_pending(id);
                drop(s);
                if let Some(err) = error {
                    this.finish_task_run(&turn_id, Some(err), cx);
                }
                cx.emit(HubEvent::ThreadChanged(id));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Publish this device's threads to the others shortly, once however
    /// often it changes meanwhile.
    fn schedule_publish(&mut self, cx: &mut Cx<Self>) {
        if self.publishing {
            return;
        }
        self.publishing = true;
        cx.spawn(async move |this, cx| {
            rt::sleep(PUBLISH_DELAY).await;
            this.update(cx, |this, _| {
                this.publishing = false;
                let s = this.s();
                live::publish(
                    s.store.threads.iter().filter(|t| t.machine.is_none()).map(|t| (t, Some(s.live_of(t.id)))),
                );
            })
            .ok();
        })
        .detach();
    }

    /// Another device asks to act on a thread that runs here.
    fn command(&mut self, method: &str, params: serde_json::Value, cx: &mut Cx<Self>) -> Result<serde_json::Value, String> {
        if method == "workspaces.add_project" {
            let path = std::path::Path::new(params["path"].as_str().ok_or("path is required")?);
            if !path.is_absolute() || !path.is_dir() {
                return Err(format!("{} is not a project directory on this device", path.display()));
            }
            let mut state = self.sm();
            let workspace = state.store.workspaces.iter_mut().find(|w| w.device.is_none()
                && params["workspace"].as_str().is_none_or(|id| id == w.id)).ok_or("workspace is gone")?;
            workspace.add_project(path);
            let result = serde_json::json!(workspace);
            state.store.save();
            drop(state);
            self.announce(HubEvent::WorkspacesChanged, cx);
            return Ok(result);
        }
        if method == "ssh.import" {
            let source = params["source"].as_str().filter(|s| !s.is_empty()).ok_or("source is required")?;
            let record: crate::ssh::migration::Record = serde_json::from_value(params["record"].clone()).map_err(|e| e.to_string())?;
            if let crate::ssh::migration::Record::Thread(t) = &record
                && (self.s().is_busy(t.id) || self.s().has_running_task(t.id))
            {
                return Err("a turn is still running in the destination thread".into());
            }
            record.apply(source, &mut self.sm().store).map_err(|err| format!("{err:#}"))?;
            self.announce(HubEvent::WorkspacesChanged, cx);
            return Ok(serde_json::json!(true));
        }
        let id = params["id"].as_u64().or_else(|| params["thread"]["id"].as_u64()).ok_or("id is required")?;
        let ours = |this: &Self| this.s().thread(id).is_some_and(|t| t.machine.is_none());
        let ok = serde_json::json!({ "ok": true });
        if method == "threads.prompt" {
            let message: UserMessage = serde_json::from_value(params["message"].clone()).map_err(|e| e.to_string())?;
            let turn_id = params["turn_id"].as_str().map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            if self.s().thread(id).is_none() {
                let mut thread: Thread = serde_json::from_value(params["thread"].clone()).map_err(|e| e.to_string())?;
                thread.machine = None;
                thread.machine_name = None;
                thread.items.clear();
                thread.native_ids.clear();
                thread.seen.clear();
                thread.context = None;
                let mut s = self.sm();
                if thread.workspace.as_ref().is_some_and(|w| !s.store.workspaces.iter().any(|ws| &ws.id == w && ws.device.is_none())) {
                    thread.workspace = None;
                }
                s.store.threads.insert(0, thread);
            } else if let Some(key) = params["thread"]["creation_key"].as_str()
                && self.s().thread(id).and_then(|t|t.creation_key.as_deref()) != Some(key) {
                return Err("thread ID is already in use".into());
            } else if !ours(self) {
                return Err("that thread does not run on this device".into());
            }
            let known = {
                let s = self.s();
                s.pending_prompts.get(&id).is_some_and(|q| q.iter().any(|p| p.turn_id == turn_id))
                    || s.recent_ends.get(&id).is_some_and(|e| e.iter().any(|e| e.turn_id == turn_id))
            };
            // Sent again (an answer that got lost): queued once.
            if !known {
                let pending = PendingPrompt { turn_id: turn_id.clone(), message, state: PromptState::Waiting };
                self.sm().pending_prompts.entry(id).or_default().push_back(pending);
                self.dispatch_prompt(id, false, cx);
            }
            self.s().store.save();
            cx.emit(HubEvent::ThreadChanged(id));
            cx.notify();
            let live = self.s().live_of(id);
            return Ok(serde_json::json!({ "turn_id": turn_id, "live": live }));
        }
        if !ours(self) {
            return Err("that thread does not run on this device".into());
        }
        let text = |key: &str| params[key].as_str().map(str::to_string).ok_or(format!("{key} is required"));
        match method {
            "threads.dispatch" => self.dispatch_prompt(id, params["steer"].as_bool().unwrap_or(false), cx),
            "threads.unqueue" => self.remove_pending_prompt(id, &text("turn_id")?, cx),
            "threads.retry" => self.retry_pending_prompt(id, &text("turn_id")?, cx),
            "threads.stop" => self.stop(id, cx),
            "threads.answer" => self.answer(id, text("request_id")?, &text("decision")?, cx),
            "threads.patch" => self.patch(id, &params, cx)?,
            other => return Err(format!("unknown method '{other}'")),
        }
        Ok(ok)
    }

    /// What another device changed on thread `id`, which runs here.
    pub(crate) fn patch(&mut self, id: u64, params: &serde_json::Value, cx: &mut Cx<Self>) -> Result<(), String> {
        let patch: live::Patch = serde_json::from_value(params.clone()).map_err(|e| e.to_string())?;
        let mut s = self.sm();
        let workspace_here = patch
            .workspace
            .as_ref()
            .is_none_or(|w| s.store.workspaces.iter().any(|ws| &ws.id == w && Some(&ws.device) == s.thread(id).map(|t| &t.machine)));
        let session = s.live_agl_session(id).map(|session| (session.id.clone(), session.machine.clone()));
        let Some(thread) = s.thread_mut(id) else { return Err("thread is gone".into()) };
        let mut configure = (None, None, None);
        if patch.agent != thread.agent || patch.model != thread.model {
            let from_label = params["from_label"].as_str().map(str::to_string).unwrap_or_else(|| {
                thread.model.clone().unwrap_or_else(|| thread.agent.clone())
            });
            let to_label = params["to_label"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| patch.model.clone().unwrap_or_else(|| patch.agent.clone()));
            if patch.agent == thread.agent {
                configure.1 = Some(patch.model.clone().unwrap_or_else(|| "default".into()));
            }
            thread.switch(patch.agent.clone(), patch.model.clone(), from_label, to_label);
        }
        if patch.effort != thread.effort {
            thread.effort = patch.effort.clone();
            configure.2 = patch.effort.clone();
        }
        if patch.access != thread.access {
            thread.access = patch.access.clone();
            configure.0 = Some(patch.access.clone());
        }
        thread.title = patch.title;
        thread.settled = patch.settled;
        if workspace_here {
            thread.workspace = patch.workspace;
        }
        s.store.save();
        drop(s);
        if let Some((session, machine)) = session
            && (configure.0.is_some() || configure.1.is_some() || configure.2.is_some())
        {
            agl_bridge::backend(machine.as_deref()).configure(&session, configure.0, configure.1, configure.2);
        }
        cx.emit(HubEvent::ThreadChanged(id));
        cx.notify();
        Ok(())
    }

    /// What `machine` says about one of its threads shown here.
    fn apply_update(&mut self, machine: String, update: live::Update, cx: &mut Cx<Self>) {
        let id = update.id;
        if update.deleted {
            let theirs = self.s().thread(id).is_some_and(|t| t.machine.as_deref() == Some(machine.as_str()));
            live::forget(&machine, id);
            if theirs {
                self.remove_thread(id, false, cx);
            }
            return;
        }
        let mut s = self.sm();
        // The same thread through a route to its device that is gone: this
        // route takes its place.
        let stale = s.thread(id).and_then(|t| t.machine.clone()).filter(|old| *old != machine && s.machine_gone(old));
        let mut route_dropped = false;
        if let Some(old) = &stale {
            if let Some(existing) = s.thread_mut(id) {
                existing.machine = Some(machine.clone());
            }
            route_dropped = s.drop_route(old);
        }
        let name = s.machine_name(&machine, None);
        let shown = s.is_shown(id);
        let (before, grew, intact) = match s.thread_mut(id) {
            // Another thread that happens to share the id: leave it.
            Some(existing) if existing.machine.as_deref() != Some(machine.as_str()) => return,
            Some(existing) => {
                let before = existing.items.len();
                let intact = update.from <= existing.items.len();
                if intact {
                    existing.items.truncate(update.from);
                    existing.items.extend(update.items);
                }
                if let Some(mut meta) = update.meta {
                    meta.items = std::mem::take(&mut existing.items);
                    meta.machine = Some(machine.clone());
                    meta.machine_name = existing.machine_name.take().or(Some(name));
                    *existing = meta;
                }
                let intact = intact
                    && existing.items.len() == update.len
                    && crate::sync::content_hash(&existing.items) == update.content.max(1);
                (before, existing.items.len() > before, intact)
            }
            None => {
                let Some(mut thread) = update.meta.filter(|_| update.from == 0) else {
                    drop(s);
                    live::refetch(machine, id);
                    return;
                };
                thread.items = update.items;
                thread.machine = Some(machine.clone());
                thread.machine_name = Some(name);
                let intact = thread.items.len() == update.len && crate::sync::content_hash(&thread.items) == update.content.max(1);
                let grew = !thread.items.is_empty();
                s.store.threads.push(thread);
                (0, grew, intact)
            }
        };
        if !intact {
            live::refetch(machine.clone(), id);
        }
        // What the owner is doing with it.
        let live = update.live;
        let was_running = s.running.contains(&id);
        if live.running {
            s.running.insert(id);
        } else {
            s.running.remove(&id);
        }
        match &live.note {
            Some(note) => {
                s.notes.insert(id, note.clone());
            }
            None => {
                s.notes.remove(&id);
            }
        }
        if live.steer {
            s.remote_steer.insert(id);
        } else {
            s.remote_steer.remove(&id);
        }
        s.remote_pending.insert(id, live.pending);
        s.rebuild_pending(id);
        if live.tasks.is_empty() {
            s.tasks.remove(&id);
        } else {
            s.tasks.insert(id, live.tasks);
        }
        let finished = was_running && !live.running;
        if (grew || finished) && !shown && !live.running {
            s.unread.insert(id);
        }
        let task_ends: Vec<(String, Option<String>)> = live
            .ended
            .iter()
            .filter(|end| s.task_runs.contains_key(&end.turn_id))
            .map(|end| (end.turn_id.clone(), end.error.clone()))
            .collect();
        if let Some(thread) = s.thread(id) {
            live::applied(&machine, thread);
        }
        // Saved once it settles or grows, not with every streamed word.
        if s.thread(id).is_some_and(|t| t.items.len() != before) || !live.running {
            s.store.ensure_workspaces(&remote::this_name());
            s.store.save();
        }
        drop(s);
        for (turn_id, error) in task_ends {
            self.finish_task_run(&turn_id, error, cx);
        }
        if route_dropped {
            self.announce(HubEvent::WorkspacesChanged, cx);
        }
        if finished {
            cx.emit(HubEvent::TurnFinished);
        }
        cx.emit(HubEvent::ThreadChanged(id));
        cx.notify();
    }

    /// Every thread `machine` has: those shown here that it lacks are gone.
    fn apply_listed(&mut self, machine: String, listed: Vec<live::Listed>, cx: &mut Cx<Self>) {
        let ids: HashSet<u64> = listed.iter().map(|l| l.id).collect();
        let gone: Vec<u64> = {
            let s = self.s();
            s.store
                .threads
                .iter()
                .filter(|t| t.machine.as_deref() == Some(machine.as_str()) && !ids.contains(&t.id))
                // One made here whose first message is still on its way.
                .filter(|t| !t.items.is_empty() && !s.outbox.contains_key(&t.id))
                .map(|t| t.id)
                .collect()
        };
        for id in gone {
            live::forget(&machine, id);
            self.remove_thread(id, false, cx);
        }
        // Connected now: the workspace shows its threads, even none.
        cx.notify();
    }

    pub fn remove_pending_prompt(&mut self, id: u64, turn_id: &str, cx: &mut Cx<Self>) {
        let owner = self.s().remote_owner(id);
        if let Some(machine) = owner {
            let mut s = self.sm();
            let here = s.outbox.get(&id).and_then(|o| o.iter().position(|p| p.turn_id == turn_id));
            match here {
                // Not there yet: it never goes.
                Some(ix) if !matches!(s.outbox[&id][ix].state, PromptState::Sending) => {
                    let prompt = s.outbox.get_mut(&id).unwrap().remove(ix);
                    delete_pasted_images(&prompt.message.images);
                    if s.outbox.get(&id).is_some_and(Vec::is_empty) {
                        s.outbox.remove(&id);
                    }
                    s.rebuild_pending(id);
                }
                Some(_) => {}
                None => ask_owner(machine, "threads.unqueue", serde_json::json!({ "id": id, "turn_id": turn_id })),
            }
            drop(s);
            cx.notify();
            return;
        }
        {
            let mut s = self.sm();
            let Some(prompts) = s.pending_prompts.get_mut(&id) else { return };
            let Some(index) = prompts.iter().position(|p| p.turn_id == turn_id && !p.is_submitted()) else { return };
            if let Some(prompt) = prompts.remove(index) {
                delete_pasted_images(&prompt.message.images);
            }
            if prompts.is_empty() {
                s.pending_prompts.remove(&id);
            }
        }
        self.finish_task_run(turn_id, Some(t("The message was removed before it was sent.").into()), cx);
        self.dispatch_prompt(id, false, cx);
        cx.notify();
    }

    pub fn retry_pending_prompt(&mut self, id: u64, turn_id: &str, cx: &mut Cx<Self>) {
        let owner = self.s().remote_owner(id);
        if let Some(machine) = owner {
            let failed_here = self.s().outbox.get(&id).is_some_and(|o| {
                o.iter().any(|p| p.turn_id == turn_id && matches!(p.state, PromptState::Failed(_)))
            });
            if failed_here {
                self.send_remote(id, machine, turn_id.to_string(), cx);
            } else {
                ask_owner(machine, "threads.retry", serde_json::json!({ "id": id, "turn_id": turn_id }));
            }
            cx.notify();
            return;
        }
        let retry = match self.sm().pending_prompt_mut(id, turn_id) {
            Some(prompt) if matches!(prompt.state, PromptState::Failed(_)) => {
                prompt.state = PromptState::Waiting;
                true
            }
            _ => false,
        };
        if retry {
            self.dispatch_prompt(id, false, cx);
            cx.notify();
        }
    }

    pub fn stop(&mut self, id: u64, cx: &mut Cx<Self>) {
        let owner = self.s().remote_owner(id);
        if let Some(machine) = owner {
            ask_owner(machine, "threads.stop", serde_json::json!({ "id": id }));
            return;
        }
        if let Some(session) = self.s().sessions.get(&id) {
            agl_bridge::backend(session.machine.as_deref()).abort(&session.id);
        }
        cx.notify();
    }

    pub fn answer(&mut self, id: u64, request_id: String, decision: &str, cx: &mut Cx<Self>) {
        let owner = self.s().remote_owner(id);
        if let Some(machine) = owner {
            ask_owner(
                machine,
                "threads.answer",
                serde_json::json!({ "id": id, "request_id": request_id, "decision": decision }),
            );
            return;
        }
        if let Some(session) = self.s().sessions.get(&id) {
            agl_bridge::backend(session.machine.as_deref()).approve(session.id.clone(), request_id, decision.to_string());
        }
        cx.notify();
    }

    /// Delete workspace `id` here (one of another device's is only removed
    /// from here); the windows showing it move on.
    pub fn delete_workspace(&mut self, id: &str, cx: &mut Cx<Self>) {
        let id = &id.to_string();
        if !crate::threads::Workspace::deletable(&self.s().store.workspaces, id) {
            return;
        }
        let Some(ws) = self.s().store.workspaces.iter().find(|w| &w.id == id).cloned() else { return };
        if ws.device.is_none() {
            // Its threads and projects go to the first workspace left here.
            for thread in self.sm().store.threads.iter_mut().filter(|t| t.workspace.as_ref() == Some(id)) {
                thread.workspace = None;
            }
            let projects = ws.projects.clone();
            if let Some(first) = self.sm().store.workspaces.iter_mut().find(|w| w.device.is_none() && &w.id != id) {
                for p in projects {
                    if !first.projects.contains(&p) {
                        first.projects.push(p);
                    }
                }
            }
        }
        // A server's workspace is kept here alone: its conversations
        // go with it, or they would bring it right back.
        if ws.on_ssh_server() {
            let threads: Vec<u64> = {
                let s = self.s();
                s.store.threads.iter().filter(|t| s.store.workspace_of(t).is_some_and(|w| &w.id == id)).map(|t| t.id).collect()
            };
            for thread in threads {
                self.remove_thread(thread, false, cx);
            }
        }
        self.sm().store.workspaces.retain(|w| &w.id != id);
        self.sm().store.ensure_workspaces(&remote::this_name());
        self.s().store.save();
        // This window and any other showing it move on.
        self.announce(HubEvent::WorkspacesChanged, cx);
        cx.notify();
    }

    /// CodeAny runs on server `machine` now: what this machine kept for it
    /// (its threads and workspaces) moves there, and from then on the server
    /// keeps them. Waits while one of its turns runs from here.
    fn move_to_server(&mut self, machine: String, cx: &mut Cx<Self>) {
        use crate::ssh::migration::records;
        let Some(server) = crate::ssh::server_of(&machine) else { return };
        if server.core || self.migrating_servers.contains(&machine) || self.server_has_pending_work(&machine) {
            return;
        }
        self.migrating_servers.insert(machine.clone());
        let batch = records(&self.s().store, &machine);
        let snapshot = serde_json::to_value(&batch);
        cx.spawn(async move |this, cx| {
            let service = agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE);
            let transfer = async {
                for mut record in batch {
                    record.transfer_assets(&machine).await?;
                    service.call("ssh.import", serde_json::json!({ "source": server.id, "record": record })).await?;
                }
                Ok::<(), anyhow::Error>(())
            }.await;
            this.update(cx, |this, cx| {
                this.migrating_servers.remove(&machine);
                if let Err(err) = transfer {
                    eprintln!("codeany: importing legacy data on {machine}: {err:#}");
                    return;
                }
                // The network yielded: edits, a new thread or a pending turn
                // mean the source still owns its data. A retry sends the delta.
                let current = records(&this.s().store, &machine);
                if snapshot.is_err() || snapshot.ok() != serde_json::to_value(&current).ok() || this.server_has_pending_work(&machine) {
                    return;
                }
                if let Err(err) = crate::ssh::set_keeps_own(&server) {
                    eprintln!("codeany: committing SSH migration: {err:#}");
                    return;
                }
                this.unload_machine(&machine, cx);
                // Keep the mounted workspace selected. save() now drops
                // the legacy rows; the first listing refreshes the view.
                this.s().store.save();
                this.announce(HubEvent::WorkspacesChanged, cx);
            }).ok();
        }).detach();
    }

    fn server_has_pending_work(&self, machine: &str) -> bool {
        let s = self.s();
        s.store.threads.iter().filter(|t| t.machine.as_deref() == Some(machine)).any(|t| {
            s.is_busy(t.id) || s.has_running_task(t.id) || s.pending_prompts.get(&t.id).is_some_and(|q| !q.is_empty())
        })
    }

    /// `machine` went out of reach: its threads are its own, so nothing of
    /// them stays here (they come back, as it has them, when it does). Its
    /// workspaces stay listed, to show it as unavailable. Tabs and tasks
    /// that point at its threads are kept for then.
    fn unload_machine(&mut self, machine: &str, cx: &mut Cx<Self>) {
        let mut s = self.sm();
        let ids: Vec<u64> =
            s.store.threads.iter().filter(|t| t.machine.as_deref() == Some(machine)).map(|t| t.id).collect();
        for id in &ids {
            if let Some(session) = s.sessions.remove(id) {
                agl_bridge::backend(session.machine.as_deref()).close(session.id);
            }
            s.running.remove(id);
            s.remote_pending.remove(id);
            s.remote_steer.remove(id);
            s.recent_ends.remove(id);
            s.notes.remove(id);
            s.unread.remove(id);
            s.tasks.remove(id);
            live::forget(machine, *id);
        }
        // A message still on its way there fails, rather than vanish.
        let waiting: Vec<u64> = ids.iter().copied().filter(|id| s.outbox.contains_key(id)).collect();
        s.store.threads.retain(|t| t.machine.as_deref() != Some(machine) || waiting.contains(&t.id));
        drop(s);
        for id in ids {
            cx.emit(HubEvent::ThreadChanged(id));
        }
        cx.notify();
    }

    /// Drop a thread; `propagate` also deletes it on the device it runs on.
    pub fn remove_thread(&mut self, id: u64, propagate: bool, cx: &mut Cx<Self>) {
        let mut s = self.sm();
        if let Some(session) = s.sessions.remove(&id) {
            agl_bridge::backend(session.machine.as_deref()).close(session.id);
        }
        s.running.remove(&id);
        s.remote_pending.remove(&id);
        s.remote_steer.remove(&id);
        s.recent_ends.remove(&id);
        s.tasks.remove(&id);
        s.tasks_seen_at.remove(&id);
        s.outbox.remove(&id);
        if let Some(prompts) = s.pending_prompts.remove(&id) {
            for prompt in prompts {
                delete_pasted_images(&prompt.message.images);
            }
        }
        if let Some(thread) = s.thread(id) {
            if let Some(machine) = thread.machine.as_deref().filter(|_| propagate) {
                crate::sync::deleted(machine, id, thread.project.clone().zip(thread.worktree.clone()));
            }
            delete_thread_files(thread);
            // Another machine's worktree is that machine's to remove.
            if let Some(worktree) = thread.worktree.clone().filter(|_| thread.machine.is_none()) {
                drop(rt::blocking(move || worktree.cleanup()));
            }
        }
        s.store.threads.retain(|t| t.id != id);
        for set in &mut s.store.tabs {
            set.retain_threads(|t| t != id);
        }
        s.unread.remove(&id);
        // A task that continued this thread has nowhere to run; one that was
        // running in it will never hear how the turn ended.
        let tasks = s.store.tasks.len();
        s.store.tasks.retain(|task| task.target != Target::Thread(id));
        let mut tasks_changed = s.store.tasks.len() != tasks;
        let stranded: Vec<String> = s.task_runs.iter().filter(|(_, run)| run.1 == id).map(|(turn, _)| turn.clone()).collect();
        for turn in stranded {
            if let Some((task_id, _)) = s.task_runs.remove(&turn)
                && let Some(task) = s.store.tasks.iter_mut().find(|task| task.id == task_id)
            {
                task.last_status = RunStatus::Failed;
                task.last_error = Some(t("The thread was deleted during the run.").into());
                tasks_changed = true;
                s.close_task_row(&task_id);
            }
        }
        s.store.save();
        drop(s);
        cx.emit(HubEvent::ThreadRemoved(id));
        if tasks_changed {
            cx.emit(HubEvent::TasksChanged);
        }
        cx.notify();
    }

    // ---- Scheduled tasks ----------------------------------------------------

    /// Add a task, or replace the one with its id. Its next run is worked
    /// out again unless neither its schedule nor its switch changed.
    pub fn save_task(&mut self, mut task: ScheduledTask, cx: &mut Cx<Self>) {
        {
            let mut s = self.sm();
            let existing = s.store.tasks.iter().position(|t| t.id == task.id);
            let unchanged = existing
                .map(|ix| &s.store.tasks[ix])
                .is_some_and(|old| old.schedule == task.schedule && old.enabled == task.enabled);
            if !unchanged {
                task.reschedule(chrono::Local::now().timestamp());
            }
            match existing {
                Some(ix) => s.store.tasks[ix] = task,
                None => s.store.tasks.push(task),
            }
            s.store.save();
        }
        self.announce(HubEvent::TasksChanged, cx);
    }

    pub fn delete_task(&mut self, id: &str, cx: &mut Cx<Self>) {
        {
            let mut s = self.sm();
            s.store.tasks.retain(|task| task.id != id);
            s.task_runs.retain(|_, run| run.0 != id);
            // Its runs' records go with its row.
            s.task_rows.remove(id);
            s.store.save();
        }
        self.announce(HubEvent::TasksChanged, cx);
    }

    /// Pause a task or let it run again, from now.
    pub fn set_task_enabled(&mut self, id: &str, enabled: bool, cx: &mut Cx<Self>) {
        {
            let mut s = self.sm();
            let Some(task) = s.store.tasks.iter_mut().find(|task| task.id == id) else { return };
            task.enabled = enabled;
            task.reschedule(chrono::Local::now().timestamp());
            s.store.save();
        }
        self.announce(HubEvent::TasksChanged, cx);
    }

    /// Run a task now, whatever its schedule says; that stays as it is.
    pub fn run_task_now(&mut self, id: &str, cx: &mut Cx<Self>) {
        self.start_task_run(id, None, cx);
    }

    /// Start every task whose time has come.
    fn run_due_tasks(&mut self, cx: &mut Cx<Self>) {
        let now = chrono::Local::now();
        let mut to_run = Vec::new();
        let mut changed = false;
        let reloaded;
        {
            let mut s = self.sm();
            // Another CodeAny on this database may have changed or run them.
            reloaded = s.store.reload_tasks();
            let mut timed_out = Vec::new();
            let mut missed = Vec::new();
            for task in &mut s.store.tasks {
                if task.last_status == RunStatus::Running
                    && task.last_run_at.is_some_and(|at| now.timestamp() - at > TASK_RUN_TIMEOUT_SECS)
                {
                    task.last_status = RunStatus::Failed;
                    task.last_error = Some(t("The run did not finish within a day.").into());
                    timed_out.push(task.id.clone());
                    changed = true;
                }
                match tasks::due(task, now.timestamp()) {
                    tasks::Due::Run => to_run.push((task.id.clone(), task.next_run_at.unwrap_or_default())),
                    tasks::Due::Missed => {
                        missed.push((task.id.clone(), task.next_run_at.unwrap_or_default()));
                        task.last_status = RunStatus::Missed;
                        task.last_error = Some(t("CodeAny was not running at the scheduled time.").into());
                        task.reschedule(now.timestamp());
                        changed = true;
                    }
                    tasks::Due::No => {}
                }
            }
            s.task_runs.retain(|_, run| !timed_out.contains(&run.0));
            for id in &timed_out {
                s.close_task_row(id);
            }
            for (id, due_at) in missed {
                s.store.record_missed_run(&id, due_at, t("CodeAny was not running at the scheduled time."));
            }
            if changed {
                s.store.save();
            }
        }
        if changed || reloaded {
            self.announce(HubEvent::TasksChanged, cx);
        }
        for (id, due_at) in to_run {
            self.start_task_run(&id, Some(due_at), cx);
        }
    }

    /// Send a task's prompt. `due_at`: this is the run its schedule called
    /// for at that time, so the next one is set; `None` is a run by hand.
    fn start_task_run(&mut self, task_id: &str, due_at: Option<i64>, cx: &mut Cx<Self>) {
        let now = chrono::Local::now();
        let scheduled = due_at.is_some();
        let task = {
            let mut s = self.sm();
            if !s.store.tasks.iter().any(|task| task.id == task_id && task.last_status != RunStatus::Running) {
                return;
            }
            let row = s.store.begin_task_run(task_id, due_at);
            let Some(task) = s.store.tasks.iter_mut().find(|task| task.id == task_id) else { return };
            let Ok(row) = row else {
                // Another CodeAny on this database started this run; wait for the next.
                task.reschedule(now.timestamp());
                s.store.save();
                drop(s);
                self.announce(HubEvent::TasksChanged, cx);
                return;
            };
            task.last_status = RunStatus::Running;
            task.last_error = None;
            task.last_run_at = Some(now.timestamp());
            task.run_count += 1;
            if scheduled {
                if task.schedule.kind == tasks::Kind::At {
                    task.enabled = false;
                }
                task.reschedule(now.timestamp());
            }
            let task = task.clone();
            if let Some(row) = row {
                s.task_rows.insert(task.id.clone(), row);
            }
            s.store.save();
            task
        };
        self.announce(HubEvent::TasksChanged, cx);
        match task.target {
            Target::Thread(id) => {
                let problem = match self.s().thread(id) {
                    None => Some(t("The thread it continues was deleted.")),
                    Some(thread) if thread.settled => Some(t("The thread it continues is archived. Unarchive it to let the task run.")),
                    Some(_) => None,
                };
                match problem {
                    Some(problem) => self.fail_task(&task.id, problem.into(), cx),
                    None => self.send_task_prompt(&task, id, cx),
                }
            }
            Target::NewThread => {
                let context = &task.context;
                let Some(project) = context.project.clone().filter(|_| context.worktree) else {
                    self.start_task_thread(&task, None, cx);
                    return;
                };
                // A worktree is named and placed by the project's repository.
                let machine = context.machine.clone();
                cx.spawn(async move |this, cx| {
                    let git = match machine.as_deref() {
                        Some(machine) => agl_bridge::backend_for(Some(machine), crate::sync::SERVICE)
                            .call("git.project", serde_json::json!({ "path": project }))
                            .await
                            .map_err(|err| format!("{err:#}"))
                            .map(|reply| serde_json::from_value::<Option<git::ProjectGit>>(reply).ok().flatten()),
                        None => Ok(rt::blocking(move || git::ProjectGit::read(&project)).await),
                    };
                    this.update(cx, |this, cx| match git {
                        Ok(Some(git)) => this.start_task_thread(&task, Some(git), cx),
                        Ok(None) => this.fail_task(&task.id, t("The project is not a Git repository, so no worktree could be made.").into(), cx),
                        Err(err) => this.fail_task(&task.id, err, cx),
                    })
                    .ok();
                })
                .detach();
            }
        }
    }

    /// Start a thread for one run of `task`, as the composer would.
    fn start_task_thread(&mut self, task: &ScheduledTask, git: Option<git::ProjectGit>, cx: &mut Cx<Self>) {
        let context = &task.context;
        let mut thread = Thread::new(context.project.clone(), context.agent.clone(), context.access.clone());
        let id = {
            let mut s = self.sm();
            while s.thread(thread.id).is_some() {
                thread.id += 1;
            }
            thread.machine_name = context.machine.as_deref().map(|machine| s.machine_name(machine, context.machine_name.as_deref()));
            thread.machine = context.machine.clone();
            // A workspace deleted since leaves the thread in its device's first.
            thread.workspace = context.workspace.clone().filter(|id| s.store.workspaces.iter().any(|w| &w.id == id));
            thread.model = context.model.clone();
            thread.effort = context.effort.clone();
            thread.title = task.title.chars().take(60).collect();
            thread.task = Some(task.id.clone());
            if let Some(git) = &git {
                thread.worktree = Some(Worktree::from_project(git, thread.id, &thread.title));
            }
            thread.start_branch = context.start_branch.clone();
            let id = thread.id;
            s.store.threads.insert(0, thread);
            id
        };
        self.send_task_prompt(task, id, cx);
    }

    fn send_task_prompt(&mut self, task: &ScheduledTask, thread: u64, cx: &mut Cx<Self>) {
        let turn_id = self.enqueue(thread, task.prompt.clone().into(), cx);
        {
            let mut s = self.sm();
            s.task_runs.insert(turn_id, (task.id.clone(), thread));
            if let Some(task) = s.store.tasks.iter_mut().find(|t| t.id == task.id) {
                task.last_thread = Some(thread);
            }
            s.store.save();
        }
        self.announce(HubEvent::TasksChanged, cx);
        cx.emit(HubEvent::ThreadChanged(thread));
    }

    /// A run that never reached an agent.
    fn fail_task(&mut self, task_id: &str, error: String, cx: &mut Cx<Self>) {
        {
            let mut s = self.sm();
            let Some(task) = s.store.tasks.iter_mut().find(|task| task.id == task_id) else { return };
            task.last_status = RunStatus::Failed;
            task.last_error = Some(error);
            s.close_task_row(task_id);
            s.store.save();
        }
        self.announce(HubEvent::TasksChanged, cx);
    }

    /// Turn `turn_id` ended; when a task was waiting on it, record how.
    fn finish_task_run(&mut self, turn_id: &str, error: Option<String>, cx: &mut Cx<Self>) {
        {
            let mut s = self.sm();
            let Some((task_id, _)) = s.task_runs.remove(turn_id) else { return };
            let Some(task) = s.store.tasks.iter_mut().find(|task| task.id == task_id) else { return };
            task.last_status = if error.is_some() { RunStatus::Failed } else { RunStatus::Succeeded };
            task.last_error = error;
            s.close_task_row(&task_id);
            s.store.save();
        }
        self.announce(HubEvent::TasksChanged, cx);
    }

    // ---- What arrives -------------------------------------------------------

    /// A thread another device wrote, deleted or has newer.
    fn apply_incoming(&mut self, incoming: crate::sync::Incoming, cx: &mut Cx<Self>) {
        use crate::sync::Incoming;
        match incoming {
            // An older CodeAny wrote back a thread that runs here.
            Incoming::Put(thread) => {
                let id = thread.id;
                let mut s = self.sm();
                // A turn under way here owns the thread until it ends. The
                // writer is shown the record again, not left believing it wrote.
                if s.is_busy(id) {
                    if let Some(here) = s.thread_mut(id) {
                        crate::sync::refused(here);
                    }
                    return;
                }
                let shown = s.is_shown(id);
                match s.thread_mut(id) {
                    // Another thread that happens to share the id: leave it.
                    Some(existing) if existing.machine.is_some() => return,
                    Some(existing) => {
                        let grew = thread.items.len() > existing.items.len();
                        *existing = thread;
                        if grew && !shown {
                            s.unread.insert(id);
                        }
                    }
                    None => s.store.threads.push(thread),
                }
                s.store.save();
                drop(s);
                cx.emit(HubEvent::ThreadChanged(id));
                cx.notify();
            }
            Incoming::PutWorkspace(ws) => {
                let mut s = self.sm();
                match s.store.workspaces.iter_mut().find(|w| w.id == ws.id) {
                    Some(existing) => *existing = ws,
                    None => s.store.workspaces.push(ws),
                }
                s.store.save();
                drop(s);
                cx.notify();
            }
            Incoming::Workspaces { machine, name, list } => {
                let mut s = self.sm();
                let mut changed = false;
                // The device says which workspaces are its own: one shown
                // under another id it went by (a direct link, the relay) is
                // the same workspace, reached now as `machine`.
                for ws in s.store.workspaces.iter_mut() {
                    if ws.device.as_deref().is_some_and(|d| d != machine && !crate::ssh::is_ssh(d))
                        && list.iter().any(|r| r.id == ws.id)
                    {
                        ws.device = Some(machine.clone());
                        ws.device_name = Some(name.clone());
                        changed = true;
                    }
                }
                for ws in s.store.workspaces.iter_mut().filter(|w| w.device.as_deref() == Some(machine.as_str())) {
                    if let Some(theirs) = list.iter().find(|r| r.id == ws.id) {
                        if (&ws.title, &ws.icon, &ws.projects, &ws.project_names, &ws.project_icons, &ws.removed_projects)
                            != (&theirs.title, &theirs.icon, &theirs.projects, &theirs.project_names, &theirs.project_icons, &theirs.removed_projects)
                        {
                            ws.title = theirs.title.clone();
                            ws.icon = theirs.icon.clone();
                            ws.projects = theirs.projects.clone();
                            ws.project_names = theirs.project_names.clone();
                            ws.project_icons = theirs.project_icons.clone();
                            ws.removed_projects = theirs.removed_projects.clone();
                            changed = true;
                        }
                    }
                }
                // Every workspace of the device shows here, as it has them.
                for theirs in &list {
                    if !s.store.workspaces.iter().any(|w| w.id == theirs.id) {
                        let mut ws = theirs.clone();
                        ws.device = Some(machine.clone());
                        ws.device_name = Some(name.clone());
                        s.store.workspaces.push(ws);
                        changed = true;
                    }
                }
                // And one it no longer has goes (a device always keeps one,
                // so an empty list says nothing). The one an older CodeAny
                // offered for all its conversations is not on any list.
                let mut gone = false;
                if !list.is_empty() {
                    let before = s.store.workspaces.len();
                    s.store.workspaces.retain(|w| {
                        w.device.as_deref() != Some(machine.as_str())
                            || w.id.starts_with(crate::threads::LEGACY_WORKSPACE)
                            || list.iter().any(|r| r.id == w.id)
                    });
                    gone = s.store.workspaces.len() != before;
                    changed |= gone;
                }
                if changed {
                    s.store.ensure_workspaces(&remote::this_name());
                    s.store.save();
                    drop(s);
                    if gone {
                        // The windows showing one that went move on.
                        self.announce(HubEvent::WorkspacesChanged, cx);
                    }
                    cx.notify();
                }
            }
            Incoming::DeleteWorkspace(id) => {
                let here = self.s().store.workspaces.iter().any(|w| w.id == id && w.device.is_none());
                if here {
                    self.delete_workspace(&id, cx);
                }
            }
            Incoming::Delete(id) => {
                let here = self.s().store.threads.iter().any(|t| t.id == id && t.machine.is_none());
                if here {
                    self.remove_thread(id, false, cx);
                }
            }
            Incoming::Command { method, params, reply } => {
                let result = self.command(&method, params, cx);
                let _ = reply.send(result);
            }
            Incoming::Live(live::Arrived::Update { machine, update }) => self.apply_update(machine, *update, cx),
            Incoming::Live(live::Arrived::Listed { machine, listed }) => self.apply_listed(machine, listed, cx),
            Incoming::Live(live::Arrived::Away { machine }) => self.unload_machine(&machine, cx),
            Incoming::MoveToServer { machine } => self.move_to_server(machine, cx),
        }
    }

    fn apply_event(&mut self, id: u64, event: AgentEvent, cx: &mut Cx<Self>) {
        let mut s = self.sm();
        let mut sent = None;
        let mut foreign = None;
        let mut idle = false;
        let mut task_done = None;
        match &event {
            AgentEvent::Status { status } => {
                // starting, running and waiting (on an approval) are all busy.
                idle = matches!(status.as_str(), "idle" | "suspended" | "closed");
                if idle {
                    if s.running.remove(&id) && !s.is_busy(id) && !s.is_shown(id) {
                        s.unread.insert(id);
                    }
                    if status == "closed" {
                        s.sessions.remove(&id);
                        s.foreign_prompts.remove(&id);
                    }
                } else {
                    s.running.insert(id);
                }
            }
            AgentEvent::UserMessage { turn_id, text } if !s.is_own_turn(id, turn_id) => {
                // Another device's (or the phone's) message in this session.
                s.foreign_prompts.entry(id).or_default().insert(turn_id.clone(), UserMessage::from_prompt(text));
            }
            AgentEvent::UserMessage { turn_id, .. } | AgentEvent::Queued { turn_id, .. } => {
                let queued = matches!(event, AgentEvent::Queued { .. });
                if let Some(pending) = s.pending_prompt_mut(id, turn_id) {
                    pending.state = PromptState::Accepted { queued };
                }
            }
            AgentEvent::TurnStarted { turn_id } => {
                s.running.insert(id);
                sent = s.take_pending_prompt(id, turn_id);
                if sent.is_none() {
                    foreign = s.take_foreign_prompt(id, turn_id);
                }
            }
            AgentEvent::Steered { turn_id, .. } => {
                sent = s.take_pending_prompt(id, turn_id);
                if sent.is_none() {
                    foreign = s.take_foreign_prompt(id, turn_id);
                }
            }
            AgentEvent::TurnEnded { turn_id, error, .. } => {
                // A message that never got a turn of its own (dropped from the queue).
                s.take_foreign_prompt(id, turn_id);
                s.record_end(id, turn_id, error.clone());
                if let Some(pending) = s.pending_prompt_mut(id, turn_id) {
                    // The agent could not launch this turn. Keep the message
                    // and its attachments available for retry.
                    let error = error.clone().unwrap_or_else(|| t("The turn did not start").into());
                    pending.state = PromptState::Failed(error.clone());
                    drop(s);
                    self.finish_task_run(turn_id, Some(error), cx);
                    cx.notify();
                    return;
                }
                task_done = Some((turn_id.clone(), error.clone()));
            }
            AgentEvent::Retrying { message } => {
                s.notes.insert(id, tf("Retrying… {message}", &[("message", message.clone())]));
            }
            AgentEvent::Heartbeat { stalled: true, idle_ms, .. } => {
                s.notes.insert(id, tf("No output for {n}s", &[("n", (idle_ms / 1000).to_string())]));
            }
            AgentEvent::TextDelta { .. } | AgentEvent::ToolStart { .. } => {
                s.notes.remove(&id);
            }
            AgentEvent::Tasks { tasks } => {
                // One that ended while nobody looked: the thread has news.
                let before = s.tasks.get(&id).map(|t| t.iter().filter(|t| t.running()).count()).unwrap_or(0);
                let after = tasks.iter().filter(|t| t.running()).count();
                if after < before && !s.is_shown(id) {
                    s.unread.insert(id);
                }
                s.tasks.insert(id, tasks.clone());
            }
            _ => {}
        }
        let turn_ended = matches!(event, AgentEvent::TurnEnded { .. });

        let Some(thread) = s.thread_mut(id) else {
            return;
        };
        let sent_message = sent.is_some() || foreign.is_some();
        if let Some(pending) = sent {
            if thread.worktree.is_none() {
                thread.start_branch = None;
            }
            thread.items.push(ChatItem::User(pending.message));
        }
        if let Some(message) = foreign {
            thread.items.push(ChatItem::User(message));
        }
        thread.apply(event);
        if sent_message || turn_ended {
            s.store.save();
        }
        if turn_ended {
            s.notes.remove(&id);
        }
        drop(s);
        if let Some((turn_id, error)) = task_done {
            self.finish_task_run(&turn_id, error, cx);
        }
        if turn_ended {
            cx.emit(HubEvent::TurnFinished);
        }
        if idle {
            self.dispatch_prompt(id, false, cx);
        }
        cx.emit(HubEvent::ThreadChanged(id));
        cx.notify();
    }
}
