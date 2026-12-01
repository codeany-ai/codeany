//! What every main window shares: the threads and settings (`Store`), the
//! agl sessions driving turns, the messages waiting to be sent, and the
//! account's other devices. One per app; each window's `AgentPanel` is a
//! view of it, showing a workspace of its own.

use std::{
    cell::{Ref, RefCell, RefMut},
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
};

use agl::protocol::{AgentEvent, AgentInfo};
use futures::StreamExt as _;
use gpui_kit::*;

use crate::{
    agl_bridge::{self, SessionOptions},
    bots::{self, Bot, GroupMessage},
    git,
    i18n::{t, tf},
    remote,
    tasks::{self, RunStatus, ScheduledTask, Target},
    threads::{ChatItem, Store, Thread, UserMessage, Worktree, delete_thread_files},
};

/// How often the account's other machines are looked up while signed in.
const HOSTS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);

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

pub(crate) enum PromptState {
    Waiting,
    Sending,
    Accepted { queued: bool },
    Failed(String),
}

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
}

/// What a window shows, for the others to know.
#[derive(Clone)]
pub(crate) struct View {
    pub window: AnyWindowHandle,
    pub panel: WeakEntity<crate::agent_panel::AgentPanel>,
    pub workspace: Option<String>,
    pub active: Option<u64>,
    /// The order windows opened in, to open them again in it.
    order: u64,
}

impl View {
    pub fn new(window: AnyWindowHandle, panel: WeakEntity<crate::agent_panel::AgentPanel>, workspace: Option<String>) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let order = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self { window, panel, workspace, active: None, order }
    }
}

/// Set as CodeAny quits: the windows closing then are the ones to reopen.
static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn quitting() {
    QUITTING.store(true, std::sync::atomic::Ordering::Relaxed);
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
    pub views: HashMap<EntityId, View>,
    /// The turns scheduled tasks are waiting on, by turn id: the task and
    /// the thread it runs in.
    task_runs: HashMap<String, (String, u64)>,
    /// The record of each task's run under way, by task id.
    task_rows: HashMap<String, i64>,
    /// Messages another device (or the phone) sent into a thread's session,
    /// by thread and turn id: added to the transcript when their turn starts,
    /// so every copy of the thread has them, not only the sender's.
    foreign_prompts: HashMap<u64, HashMap<String, UserMessage>>,
    /// How many more replies the bots of each group chat may set off in one
    /// another before the user writes again, by group thread.
    group_hops: HashMap<u64, u32>,
}

impl Shared {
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
        self.running.contains(&id) && self.live_agl_session(id).is_some_and(|s| s.features.iter().any(|f| f == "steer"))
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
    pub fn view_of(&self, workspace: &str, except: EntityId) -> Option<View> {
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
    pub fn prune(&mut self, cx: &App) {
        let alive: Vec<WindowId> = cx.windows().iter().map(|w| w.window_id()).collect();
        let before = self.views.len();
        self.views.retain(|_, v| alive.contains(&v.window.window_id()));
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

impl Hub {
    /// Tell every window.
    pub fn announce(&mut self, event: HubEvent, cx: &mut Context<Self>) {
        cx.emit(event);
        cx.notify();
    }
}

pub struct Hub {
    shared: Rc<RefCell<Shared>>,
}

impl EventEmitter<HubEvent> for Hub {}

struct GlobalHub(Entity<Hub>);
impl Global for GlobalHub {}

/// The app's hub, made (and the sync started) on first use.
pub fn hub(cx: &mut App) -> Entity<Hub> {
    if let Some(hub) = cx.try_global::<GlobalHub>() {
        return hub.0.clone();
    }
    let hub = cx.new(Hub::new);
    cx.set_global(GlobalHub(hub.clone()));
    hub
}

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
        // A server has no CodeAny to take the file: it goes over SSH.
        if crate::ssh::is_ssh(machine) {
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

impl Hub {
    fn new(cx: &mut Context<Self>) -> Self {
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

        let migrated =
            migrate_bot_chats(&mut store) | migrate_groups(&mut store) | name_worktrees(&mut store) | retarget_chat_tasks(&mut store);
        if tidy_bot_folders(&mut store) || migrated {
            store.save();
        }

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
                cx.background_executor().timer(TASKS_INTERVAL).await;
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
                cx.background_executor().timer(HOSTS_INTERVAL).await;
            }
        })
        .detach();

        Self {
            shared: Rc::new(RefCell::new(Shared {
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
                group_hops: HashMap::new(),
            })),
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

    fn set_hosts(&mut self, hosts: Vec<remote::Device>, cx: &mut Context<Self>) {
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
    fn sweep_unpaired_routes(&mut self, cx: &mut Context<Self>) {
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
    pub fn refresh_hosts(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let hosts = other_machines().await;
            this.update(cx, |this, cx| this.set_hosts(hosts, cx)).ok();
        })
        .detach();
    }

    /// Detect `machine`'s agents (again); `AgentsDetected` tells when done.
    pub fn detect_agents(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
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
    pub fn enqueue(&mut self, id: u64, message: UserMessage, cx: &mut Context<Self>) -> String {
        let pending = PendingPrompt::new(message);
        let turn_id = pending.turn_id.clone();
        self.sm().pending_prompts.entry(id).or_default().push_back(pending);
        self.dispatch_prompt(id, false, cx);
        self.s().store.save();
        turn_id
    }

    /// Open the thread's agl session and subscribe to it; the session id.
    fn open_session(&mut self, id: u64, cx: &mut Context<Self>) -> Task<Result<String, String>> {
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
            cwd: thread.cwd(thread.member_of.and_then(|chat| s.thread(chat))),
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
                    cx.background_executor()
                        .spawn(async move {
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
                let shared = this
                    .read_with(cx, |this, _| {
                        let s = this.s();
                        worktree.as_ref().is_some_and(|w| s.store.threads.iter().any(|t| t.id != id && t.worktree.as_ref().is_some_and(|o| o.same(w))))
                    })
                    .unwrap_or(true);
                if !exists {
                    // Deletion can arrive while checkout is still in flight;
                    // a worktree another thread works in stays.
                    if let Some(worktree) = worktree.filter(|_| !shared) {
                        if let Some(machine) = machine.as_deref() {
                            crate::sync::deleted(machine, id, Some((project, worktree)));
                        } else {
                            cx.background_executor().spawn(async move { worktree.cleanup() }).detach();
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

    pub fn dispatch_prompt(&mut self, id: u64, steer: bool, cx: &mut Context<Self>) {
        let mut s = self.sm();
        let running = s.running.contains(&id);
        if running && !(steer && s.can_steer(id)) {
            return;
        }
        // A message that starts a new session (a scheduled run's, so set):
        // the agent leaves the thread so far behind, which stays shown.
        let fresh = !running
            && s.pending_prompts.get(&id).and_then(VecDeque::front).is_some_and(|p| matches!(p.state, PromptState::Waiting) && p.message.fresh);
        if fresh {
            if let Some(session) = s.sessions.remove(&id) {
                agl_bridge::backend(session.machine.as_deref()).close(session.id);
            }
            if let Some(thread) = s.thread_mut(id) {
                thread.native_ids.clear();
                let seen = thread.items.len();
                let agent = thread.agent.clone();
                thread.seen.values_mut().for_each(|n| *n = seen);
                thread.seen.insert(agent, seen);
                thread.context = None;
            }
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
        // A bot's session starts with who it is.
        let persona = match s.thread(id).and_then(|t| Some((t.bot.as_deref()?, t.member_of))) {
            Some((bot, member_of)) if session.is_none() && !running => {
                // In a group's chat, the group's rules and what it remembers too.
                let group = member_of.and_then(|m| s.thread(m)).filter(|t| t.is_group_chat()).and_then(|t| s.store.group_of(t));
                let group = group.map(|g| (g.rules.clone(), bots::read_memory_at(&bots::group_memory_path(&g.id))));
                let setting = match &group {
                    Some((rules, memory)) => bots::Setting::Group { rules, memory },
                    None => bots::Setting::Private,
                };
                s.store.bot(bot).map(|b| bots::persona(b, &bots::read_memory(&b.id), setting)).unwrap_or_default()
            }
            _ => String::new(),
        };
        let Some(pending) = s.pending_prompts.get_mut(&id).and_then(VecDeque::front_mut) else {
            return;
        };
        if !matches!(pending.state, PromptState::Waiting) {
            return;
        }
        let turn_id = pending.turn_id.clone();
        let mut message = pending.message.clone();
        let prefix = briefing + &persona + &context;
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

    pub fn remove_pending_prompt(&mut self, id: u64, turn_id: &str, cx: &mut Context<Self>) {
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

    pub fn retry_pending_prompt(&mut self, id: u64, turn_id: &str, cx: &mut Context<Self>) {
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

    pub fn stop(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(session) = self.s().sessions.get(&id) {
            agl_bridge::backend(session.machine.as_deref()).abort(&session.id);
        }
        cx.notify();
    }

    pub fn answer(&mut self, id: u64, request_id: String, decision: &str, cx: &mut Context<Self>) {
        if let Some(session) = self.s().sessions.get(&id) {
            agl_bridge::backend(session.machine.as_deref()).approve(session.id.clone(), request_id, decision.to_string());
        }
        cx.notify();
    }

    /// Delete workspace `id` here (one of another device's is only removed
    /// from here); the windows showing it move on.
    pub fn delete_workspace(&mut self, id: &str, cx: &mut Context<Self>) {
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
            for bot in self.sm().store.bots.iter_mut().filter(|b| b.workspace.as_ref() == Some(id)) {
                bot.workspace = None;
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

    /// Drop a thread; `propagate` also deletes it on the device it runs on.
    pub fn remove_thread(&mut self, id: u64, propagate: bool, cx: &mut Context<Self>) {
        // A group chat takes its bots' work with it; a bot's work leaves its group.
        let (members, group, entity) = {
            let s = self.s();
            (
                // Its bots' threads, a private chat's earlier topics too.
                s.store.threads.iter().filter(|t| t.member_of == Some(id)).map(|t| t.id).collect::<Vec<_>>(),
                s.thread(id).and_then(|t| t.member_of),
                // A group goes with its chat.
                s.thread(id).filter(|t| t.is_group_chat()).and_then(|t| t.group.as_ref()?.group.clone()),
            )
        };
        if let Some(entity) = &entity {
            self.sm().store.groups.retain(|g| &g.id != entity);
        }
        for member in members {
            self.remove_thread(member, false, cx);
        }
        if let Some(group) = group
            && let Some(g) = self.sm().thread_mut(group).and_then(|t| t.group.as_mut())
        {
            g.members.retain(|_, m| *m != id);
            g.topics.retain(|t| t.thread != id);
        }
        self.sm().group_hops.remove(&id);
        let mut s = self.sm();
        if let Some(session) = s.sessions.remove(&id) {
            agl_bridge::backend(session.machine.as_deref()).close(session.id);
        }
        s.running.remove(&id);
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
            // Another machine's worktree is that machine's to remove, and
            // one another thread still works in stays.
            let shared = |w: &Worktree| s.store.threads.iter().any(|t| t.id != id && t.worktree.as_ref().is_some_and(|o| o.same(w)));
            if let Some(worktree) = thread.worktree.clone().filter(|w| thread.machine.is_none() && !shared(w)) {
                cx.background_executor()
                    .spawn(async move { worktree.cleanup() })
                    .detach();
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
        s.store.tasks.retain(|task| match &task.target {
            Target::Thread(thread) => *thread != id,
            // A group goes with its chat, and its tasks with it.
            Target::Group(group) => entity.as_ref() != Some(group),
            Target::NewThread | Target::Bot(_) => true,
        });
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

    // ---- Bots ---------------------------------------------------------------

    /// Add a bot, or replace the one with its id. Its chats follow: the
    /// agent, model and access of the next turn, and the name.
    pub fn save_bot(&mut self, bot: Bot, cx: &mut Context<Self>) {
        let mut s = self.sm();
        bots::write_profile(&bot);
        let (persona_changed, folder_changed) = match s.store.bots.iter_mut().find(|b| b.id == bot.id) {
            Some(old) => {
                let changed = bots::persona(old, "", bots::Setting::Private) != bots::persona(&bot, "", bots::Setting::Private);
                let moved = old.folder != bot.folder;
                *old = bot.clone();
                (changed, moved)
            }
            None => {
                s.store.bots.insert(0, bot.clone());
                (false, false)
            }
        };
        let ids: Vec<u64> = s.store.threads.iter().filter(|t| t.bot.as_deref() == Some(&bot.id)).map(|t| t.id).collect();
        for id in ids {
            let busy = s.is_busy(id);
            let Some(thread) = s.thread_mut(id) else { continue };
            // Its chat is named after it, and its topics work in its folder.
            if thread.is_bot_chat() {
                thread.title = bot.name.clone();
                if let Some(group) = &mut thread.group {
                    group.folder = bot.folder.clone();
                }
            }
            let private = thread.member_of;
            if busy {
                continue;
            }
            // New instructions take a new session, which starts with them,
            // and a new folder one there; the agent resumes its conversation.
            let moved = folder_changed && private.and_then(|c| s.thread(c)).is_some_and(|t| t.is_bot_chat());
            if (persona_changed || moved) && let Some(session) = s.sessions.remove(&id) {
                agl_bridge::backend(session.machine.as_deref()).close(session.id);
            }
            let Some(thread) = s.thread_mut(id) else { continue };
            let from = crate::threads::agent_name(&thread.agent);
            let to = crate::threads::agent_name(&bot.agent);
            let (from, to) = (
                thread.model.clone().map_or(from.clone(), |m| format!("{from} · {m}")),
                bot.model.clone().map_or(to.clone(), |m| format!("{to} · {m}")),
            );
            thread.switch(bot.agent.clone(), bot.model.clone(), from, to);
            thread.effort = bot.effort.clone();
            thread.access = bot.access.clone();
        }
        // Its groups name it.
        let bots = s.store.bots.clone();
        for group in s.store.groups.iter().filter(|g| g.bots.contains(&bot.id)) {
            bots::write_group_profile(group, &bots);
        }
        s.store.save();
        drop(s);
        cx.notify();
    }

    /// Delete bot `id`, its private chats, and its place in group chats.
    pub fn delete_bot(&mut self, id: &str, cx: &mut Context<Self>) {
        let threads: Vec<u64> = self
            .s()
            .store
            .threads
            .iter()
            .filter(|t| t.bot.as_deref() == Some(id))
            .map(|t| t.id)
            .collect();
        for thread in threads {
            self.remove_thread(thread, false, cx);
        }
        let mut s = self.sm();
        s.store.bots.retain(|b| b.id != id);
        // Its memory, its chats' folders and their transcripts.
        let _ = std::fs::remove_dir_all(crate::paths::bot_dir(id));
        for thread in s.store.threads.iter_mut() {
            if let Some(group) = &mut thread.group {
                group.bots.retain(|b| b != id);
                group.members.remove(id);
                group.seen.remove(id);
            }
        }
        let bots = s.store.bots.clone();
        for group in s.store.groups.iter_mut().filter(|g| g.bots.iter().any(|b| b == id)) {
            group.bots.retain(|b| b != id);
            bots::write_group_profile(group, &bots);
        }
        // Its own routines, and the tasks that talk to it, go with it.
        s.store.tasks.retain(|task| task.target != Target::Bot(id.to_string()) && task.owner != tasks::Owner::Bot(id.to_string()));
        s.store.save();
        drop(s);
        self.announce(HubEvent::TasksChanged, cx);
        cx.notify();
    }

    /// The private chat with `bot`: a bot has one, made the first time.
    pub fn bot_chat(&mut self, bot: &str, cx: &mut Context<Self>) -> Option<u64> {
        let existing = self
            .s()
            .store
            .threads
            .iter()
            .filter(|t| t.is_bot_chat() && t.group.is_some() && t.bot.as_deref() == Some(bot))
            .max_by_key(|t| (!t.settled, t.updated_at, t.id))
            .map(|t| t.id);
        if let Some(id) = existing {
            return Some(id);
        }
        let mut s = self.sm();
        let bot = s.store.bot(bot)?.clone();
        let mut thread = bot_chat_thread(&bot);
        // In the bot's workspace, as its chats belong there.
        thread.workspace = s.store.bot_workspace(&bot).map(|w| w.id.clone());
        let id = thread.id;
        s.store.threads.insert(0, thread);
        s.store.save();
        drop(s);
        cx.notify();
        Some(id)
    }

    /// Add a group, or change the one with its id, and keep its chat in
    /// step: named after it, with its bots, working in its folder. A bot
    /// taken out leaves its work behind; one still in starts a new session
    /// (resuming its conversation) when the rules or folder changed. The id
    /// of its chat, made for a new group in `workspace`.
    pub fn save_group(&mut self, group: bots::Group, workspace: Option<String>, cx: &mut Context<Self>) -> u64 {
        let (chat, gone) = {
            let mut s = self.sm();
            let old = s.store.group(&group.id).cloned();
            match s.store.groups.iter_mut().find(|g| g.id == group.id) {
                Some(slot) => *slot = group.clone(),
                None => s.store.groups.insert(0, group.clone()),
            }
            let members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
            bots::write_group_profile(&group, &members);
            let existing = s
                .store
                .threads
                .iter()
                .find(|t| t.is_group_chat() && t.group.as_ref().and_then(|c| c.group.as_deref()) == Some(group.id.as_str()))
                .map(|t| t.id);
            match existing {
                None => {
                    let mut thread = Thread::new(None, String::new(), s.store.access.clone());
                    thread.title = group.name.clone();
                    thread.workspace = workspace;
                    thread.group = Some(bots::Chat {
                        group: Some(group.id.clone()),
                        bots: group.bots.clone(),
                        folder: group.folder.clone(),
                        ..Default::default()
                    });
                    let id = thread.id;
                    s.store.threads.insert(0, thread);
                    (id, Vec::new())
                }
                Some(id) => {
                    let thread = s.thread_mut(id).expect("the chat is there");
                    thread.title = group.name.clone();
                    let chat = thread.group.as_mut().expect("a chat");
                    let gone: Vec<u64> = chat.members.iter().filter(|(bot, _)| !group.bots.contains(bot)).map(|(_, m)| *m).collect();
                    chat.members.retain(|bot, _| group.bots.contains(bot));
                    chat.seen.retain(|bot, _| group.bots.contains(bot));
                    chat.bots = group.bots.clone();
                    chat.folder = group.folder.clone();
                    let renewed = old.is_some_and(|old| old.folder != group.folder || old.rules != group.rules);
                    if renewed {
                        let idle: Vec<u64> =
                            s.store.threads.iter().filter(|t| t.member_of == Some(id)).map(|t| t.id).filter(|m| !s.is_busy(*m)).collect();
                        for member in idle {
                            if let Some(session) = s.sessions.remove(&member) {
                                agl_bridge::backend(session.machine.as_deref()).close(session.id);
                            }
                        }
                    }
                    (id, gone)
                }
            }
        };
        for member in gone {
            self.remove_thread(member, false, cx);
        }
        self.s().store.save();
        cx.notify();
        chat
    }

    /// The user (or a scheduled task, for them) writes in chat `id`: a bot's
    /// chat has its bot answer; a group's, the bots it mentions, or with
    /// none mentioned, each bot that has something to say. The turns asked
    /// of them, by id.
    pub fn send_to_group(&mut self, id: u64, message: UserMessage, cx: &mut Context<Self>) -> Vec<String> {
        let targets = {
            let mut s = self.sm();
            let Some(thread) = s.thread(id) else { return Vec::new() };
            let Some(group) = &thread.group else { return Vec::new() };
            let members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
            let mentioned = bots::mentions(&message.text, &members);
            let targets: Vec<(String, bool)> = if thread.bot.is_some() {
                // A private chat: the bot answers whatever is said.
                group.bots.iter().map(|b| (b.clone(), true)).collect()
            } else if mentioned.is_empty() {
                members.iter().map(|b| (b.id.clone(), false)).collect()
            } else {
                mentioned.into_iter().map(|b| (b, true)).collect()
            };
            let thread = s.thread_mut(id).expect("the thread is there");
            let mut said = GroupMessage::user(message.text, message.images);
            said.task = message.task;
            thread.group.as_mut().expect("a group").messages.push(said);
            thread.updated_at = crate::threads::now_secs();
            s.group_hops.insert(id, bots::MAX_BOT_HOPS);
            targets
        };
        let turns = targets.into_iter().filter_map(|(bot, mentioned)| self.wake_member(id, &bot, mentioned, cx)).collect();
        self.s().store.save();
        cx.emit(HubEvent::ThreadChanged(id));
        cx.notify();
        turns
    }

    /// Give `bot` the messages of group `id` it has not seen, in its member
    /// thread (made on first use), for it to answer; the turn asked of it.
    fn wake_member(&mut self, id: u64, bot: &str, mentioned: bool, cx: &mut Context<Self>) -> Option<String> {
        let (member, message) = {
            let mut s = self.sm();
            let Some(me) = s.store.bot(bot).cloned() else { return None };
            let Some(thread) = s.thread(id) else { return None };
            let Some(group) = thread.group.clone() else { return None };
            let title = thread.title.clone();
            let workspace = thread.workspace.clone();
            let members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
            let refs: Vec<&Bot> = members.iter().collect();
            let from = group.seen.get(bot).copied().unwrap_or(0).min(group.messages.len());
            let new = &group.messages[from..];
            // Its own words it knows; nothing new, nothing to answer.
            if !new.iter().any(|m| m.from.as_deref() != Some(bot)) {
                return None;
            }
            let images: Vec<std::path::PathBuf> = new.iter().flat_map(|m| m.images.clone()).collect();
            if thread.bot.is_some() {
                let (member, text) = next_topic(&mut s, id, &me, from);
                (member, UserMessage { text, images, ..Default::default() })
            } else {
                let shared = thread.chat_workspace().unwrap_or_else(|| crate::paths::thread_dir(id));
                // Its thread here, unless that has grown large or gone cold:
                // then a fresh one, which goes on from the group's last messages.
                let current = group.members.get(bot).copied().filter(|m| s.thread(*m).is_some());
                let current = current.filter(|m| at_work(&s, *m) || !worn(&s, *m));
                let earlier = if current.is_none() { &group.messages[..from] } else { &[][..] };
                let text = bots::group_prompt(&title, &me, &refs, earlier, new, mentioned, &shared);
                let member = match current {
                    Some(member) => member,
                    None => {
                        let mut thread = bot_thread(&me, format!("{} · {}", me.name, title));
                        // In a group, the group's folder, not the bot's own.
                        thread.project = None;
                        thread.member_of = Some(id);
                        thread.workspace = workspace;
                        let member = thread.id;
                        s.store.threads.push(thread);
                        member
                    }
                };
                let thread = s.thread_mut(id).expect("the group is there");
                let group = thread.group.as_mut().expect("a group");
                group.members.insert(bot.to_string(), member);
                group.seen.insert(bot.to_string(), group.messages.len());
                (member, UserMessage { text, images, ..Default::default() })
            }
        };
        Some(self.enqueue(member, message, cx))
    }

    /// A bot's thread `id` finished a turn: what it asked to remember goes
    /// to its memory, or in a group chat to the group's (and out of the
    /// answer either way), and a topic that asked for the next to start
    /// fresh is marked so.
    fn bot_turn_ended(&mut self, id: u64) {
        let mut s = self.sm();
        let Some(thread) = s.thread(id) else { return };
        let Some(bot) = thread.bot.clone() else { return };
        let chat = thread.member_of;
        let group_chat = chat.and_then(|c| s.thread(c)).filter(|t| t.is_group_chat());
        let in_group = group_chat.is_some();
        let group = group_chat.and_then(|t| t.group.as_ref()?.group.clone());
        let Some(thread) = s.thread_mut(id) else { return };
        let start = thread.items.iter().rposition(|i| matches!(i, ChatItem::User(_))).map_or(0, |ix| ix + 1);
        let (mut shared, mut mine) = (Vec::new(), Vec::new());
        let mut new_topic = false;
        for item in &mut thread.items[start..] {
            if let ChatItem::Assistant(text) = item {
                let (shown, notes, personal) = bots::take_scoped_memories(text);
                if !notes.is_empty() || !personal.is_empty() {
                    *text = shown;
                    shared.extend(notes);
                    mine.extend(personal);
                }
                let (shown, asked) = bots::take_new_topic(text);
                if asked {
                    *text = shown;
                    new_topic = true;
                }
            }
        }
        match group {
            Some(group) => bots::remember_at(&bots::group_memory_path(&group), &shared),
            None => mine.append(&mut shared),
        }
        bots::remember(&bot, &mine);
        // Only a private chat's topic may start the next one.
        if new_topic
            && !in_group
            && let Some(group) = chat.and_then(|c| s.thread_mut(c)).and_then(|t| t.group.as_mut())
        {
            group.new_topic = true;
        }
        s.store.save();
    }

    /// Member thread `id` finished a turn: post its answer to its group,
    /// and wake the bots it mentions.
    fn member_turn_ended(&mut self, id: u64, cx: &mut Context<Self>) {
        let (group_id, bot, reply, error) = {
            let s = self.s();
            let Some(thread) = s.thread(id) else { return };
            let (Some(group_id), Some(bot)) = (thread.member_of, thread.bot.clone()) else { return };
            let (reply, error) = turn_answer(&thread.items);
            (group_id, bot, reply, error)
        };
        let mut message = match (reply, error) {
            (Some(text), _) if !bots::is_pass(&text) => GroupMessage::bot(&bot, text, false),
            (Some(_), _) | (None, None) => return,
            (None, Some(error)) => GroupMessage::bot(&bot, error, true),
        };
        message.thread = Some(id);
        self.post_to_group(group_id, &bot, message, cx);
    }

    /// A member's prompt could not be sent: say so in the group, and drop
    /// it so the bot's next turn is not held up behind it.
    fn member_failed(&mut self, id: u64, turn_id: &str, error: String, cx: &mut Context<Self>) {
        let Some((group_id, bot)) = self.s().thread(id).and_then(|t| Some((t.member_of?, t.bot.clone()?))) else { return };
        {
            let mut s = self.sm();
            if let Some(prompts) = s.pending_prompts.get_mut(&id) {
                prompts.retain(|p| p.turn_id != turn_id);
                if prompts.is_empty() {
                    s.pending_prompts.remove(&id);
                }
            }
        }
        self.post_to_group(group_id, &bot.clone(), GroupMessage::bot(&bot, error, true), cx);
        self.dispatch_prompt(id, false, cx);
    }

    fn post_to_group(&mut self, group_id: u64, bot: &str, message: GroupMessage, cx: &mut Context<Self>) {
        let wake: Vec<String> = {
            let mut s = self.sm();
            let members: Vec<Bot> = match s.thread(group_id).and_then(|t| t.group.as_ref()) {
                Some(group) => group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect(),
                None => return,
            };
            let mentioned: Vec<String> = if message.error {
                Vec::new()
            } else {
                bots::mentions(&message.text, &members).into_iter().filter(|b| b != bot).collect()
            };
            let thread = s.thread_mut(group_id).expect("the group is there");
            thread.updated_at = crate::threads::now_secs();
            let group = thread.group.as_mut().expect("a group");
            group.messages.push(message);
            // It has seen what it wrote.
            if group.seen.get(bot).copied() == Some(group.messages.len() - 1) {
                group.seen.insert(bot.to_string(), group.messages.len());
            }
            if !s.is_shown(group_id) {
                s.unread.insert(group_id);
            }
            save_group_transcript(&s, group_id);
            let hops = s.group_hops.entry(group_id).or_insert(0);
            let take = (*hops as usize).min(mentioned.len());
            *hops -= take as u32;
            mentioned.into_iter().take(take).collect()
        };
        for other in wake {
            let _ = self.wake_member(group_id, &other, true, cx);
        }
        self.s().store.save();
        cx.emit(HubEvent::ThreadChanged(group_id));
        cx.emit(HubEvent::TurnFinished);
        cx.notify();
    }

    /// Stop every bot working in group chat `id`, and what is queued for them.
    pub fn stop_group(&mut self, id: u64, cx: &mut Context<Self>) {
        let members: Vec<u64> = self
            .s()
            .thread(id)
            .and_then(|t| t.group.as_ref())
            .map(|g| g.members.values().copied().collect())
            .unwrap_or_default();
        self.sm().group_hops.insert(id, 0);
        for member in members {
            let waiting: Vec<String> = self
                .s()
                .pending_prompts
                .get(&member)
                .map(|p| p.iter().filter(|p| !p.is_submitted()).map(|p| p.turn_id.clone()).collect())
                .unwrap_or_default();
            for turn in waiting {
                self.remove_pending_prompt(member, &turn, cx);
            }
            self.stop(member, cx);
        }
    }

    /// The bots of group chat `id` at work on an answer, by bot id.
    pub fn group_busy(&self, id: u64) -> Vec<String> {
        let s = self.s();
        s.thread(id)
            .and_then(|t| t.group.as_ref())
            .map(|g| {
                g.bots
                    .iter()
                    .filter(|b| g.members.get(*b).is_some_and(|m| s.is_busy(*m) || s.pending_prompts.contains_key(m)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    // ---- Scheduled tasks ----------------------------------------------------

    /// Add a task, or replace the one with its id. Its next run is worked
    /// out again unless neither its schedule nor its switch changed.
    pub fn save_task(&mut self, mut task: ScheduledTask, cx: &mut Context<Self>) {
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

    pub fn delete_task(&mut self, id: &str, cx: &mut Context<Self>) {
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
    pub fn set_task_enabled(&mut self, id: &str, enabled: bool, cx: &mut Context<Self>) {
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
    pub fn run_task_now(&mut self, id: &str, cx: &mut Context<Self>) {
        self.start_task_run(id, None, cx);
    }

    /// Start every task whose time has come.
    fn run_due_tasks(&mut self, cx: &mut Context<Self>) {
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
    fn start_task_run(&mut self, task_id: &str, due_at: Option<i64>, cx: &mut Context<Self>) {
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
        match task.target.clone() {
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
            Target::Bot(bot) => {
                // Its one chat, made if it has none yet.
                let chat = if self.s().store.bot(&bot).is_some() { self.bot_chat(&bot, cx) } else { None };
                match chat {
                    None => self.fail_task(&task.id, t("The bot it talks to was deleted.").into(), cx),
                    Some(chat) => {
                        if task.fresh
                            && let Some(group) = self.sm().thread_mut(chat).and_then(|t| t.group.as_mut())
                        {
                            group.new_topic = true;
                        }
                        self.send_task_to_chat(&task, chat, cx);
                    }
                }
            }
            Target::Group(group) => {
                let chat = self
                    .s()
                    .store
                    .threads
                    .iter()
                    .find(|t| t.is_group_chat() && t.group.as_ref().and_then(|c| c.group.as_deref()) == Some(group.as_str()))
                    .map(|t| t.id);
                match chat {
                    None => self.fail_task(&task.id, t("The group it talks to was deleted.").into(), cx),
                    Some(chat) => self.send_task_to_chat(&task, chat, cx),
                }
            }
            Target::NewThread => {
                let context = &task.context;
                // Going on in a worktree picked needs nothing made.
                let Some(project) = context.project.clone().filter(|_| context.worktree && context.reuse_worktree.is_none()) else {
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
                        None => Ok(cx.background_executor().spawn(async move { git::ProjectGit::read(&project) }).await),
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
    fn start_task_thread(&mut self, task: &ScheduledTask, git: Option<git::ProjectGit>, cx: &mut Context<Self>) {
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
            if let Some(worktree) = &context.reuse_worktree {
                thread.worktree = Some(worktree.clone());
            } else {
                if let Some(git) = &git {
                    thread.worktree = Some(Worktree::from_project(git, thread.id, &thread.title));
                }
                thread.start_branch = context.start_branch.clone();
            }
            let id = thread.id;
            s.store.threads.insert(0, thread);
            id
        };
        self.send_task_prompt(task, id, cx);
    }

    fn send_task_prompt(&mut self, task: &ScheduledTask, thread: u64, cx: &mut Context<Self>) {
        // Marked as the task's; a run of a task that starts afresh, in the
        // thread it continues, starts a new session there.
        let fresh = task.fresh && task.target == Target::Thread(thread);
        let message = UserMessage { text: task.prompt.clone(), task: Some(task.id.clone()), fresh, ..Default::default() };
        let turn_id = self.enqueue(thread, message, cx);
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

    /// Send a task's prompt into chat `chat`, a bot's or a group's, as the
    /// user would: the run ends when the first bot asked has answered.
    fn send_task_to_chat(&mut self, task: &ScheduledTask, chat: u64, cx: &mut Context<Self>) {
        let message = UserMessage { text: task.prompt.clone(), task: Some(task.id.clone()), ..Default::default() };
        let turns = self.send_to_group(chat, message, cx);
        if turns.is_empty() {
            self.fail_task(&task.id, t("No bot in the chat could answer.").into(), cx);
            return;
        }
        {
            let mut s = self.sm();
            for turn in turns {
                s.task_runs.insert(turn, (task.id.clone(), chat));
            }
            if let Some(task) = s.store.tasks.iter_mut().find(|t| t.id == task.id) {
                task.last_thread = Some(chat);
            }
            s.store.save();
        }
        self.announce(HubEvent::TasksChanged, cx);
    }

    /// A run that never reached an agent.
    fn fail_task(&mut self, task_id: &str, error: String, cx: &mut Context<Self>) {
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
    fn finish_task_run(&mut self, turn_id: &str, error: Option<String>, cx: &mut Context<Self>) {
        {
            let mut s = self.sm();
            let Some((task_id, _)) = s.task_runs.remove(turn_id) else { return };
            // One answer ends a run sent to several bots.
            s.task_runs.retain(|_, run| run.0 != task_id);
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
    fn apply_incoming(&mut self, incoming: crate::sync::Incoming, cx: &mut Context<Self>) {
        use crate::sync::Incoming;
        match incoming {
            Incoming::Put(thread) | Incoming::Mirror(thread) => {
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
                // The same thread through a route to its device that is gone
                // (a direct link since replaced by the relay gives the device
                // another id): the copy from the device as it is reached now
                // takes its place, or it would never be updated again.
                let stale = s
                    .thread(id)
                    .and_then(|existing| existing.machine.clone())
                    .filter(|old| thread.machine.is_some() && thread.machine.as_ref() != Some(old) && s.machine_gone(old));
                let mut route_dropped = false;
                if let Some(old) = &stale {
                    if let Some(existing) = s.thread_mut(id) {
                        existing.machine = thread.machine.clone();
                    }
                    route_dropped = s.drop_route(old);
                }
                match s.thread_mut(id) {
                    // Another thread that happens to share the id: leave it.
                    Some(existing) if existing.machine != thread.machine => return,
                    Some(existing) => {
                        let grew = thread.items.len() > existing.items.len();
                        *existing = thread;
                        if grew && !shown {
                            s.unread.insert(id);
                        }
                    }
                    None => s.store.threads.push(thread),
                }
                // A device seen for the first time gets a workspace to show it in.
                s.store.ensure_workspaces(&remote::this_name());
                s.store.save();
                drop(s);
                if route_dropped {
                    // A window showing a workspace that went moves on.
                    self.announce(HubEvent::WorkspacesChanged, cx);
                }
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
                            || w.id.starts_with(crate::workspace_switcher::LEGACY)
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
            Incoming::Resend { machine, listed } => {
                let missing: Vec<Thread> = self
                    .s()
                    .store
                    .threads
                    .iter()
                    .filter(|t| t.machine.as_deref() == Some(machine.as_str()) && !listed.contains(&t.id))
                    .cloned()
                    .collect();
                crate::sync::resend(&missing);
            }
            Incoming::Gone { machine, id } => {
                let theirs = self.s().store.threads.iter().any(|t| t.id == id && t.machine.as_deref() == Some(machine.as_str()));
                if theirs {
                    self.remove_thread(id, false, cx);
                }
            }
        }
    }

    fn apply_event(&mut self, id: u64, event: AgentEvent, cx: &mut Context<Self>) {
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
                if let Some(pending) = s.pending_prompt_mut(id, turn_id) {
                    // The agent could not launch this turn. Keep the message
                    // and its attachments available for retry.
                    let error = error.clone().unwrap_or_else(|| t("The turn did not start").into());
                    pending.state = PromptState::Failed(error.clone());
                    drop(s);
                    self.finish_task_run(turn_id, Some(error.clone()), cx);
                    self.member_failed(id, turn_id, error, cx);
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
            self.bot_turn_ended(id);
            self.member_turn_ended(id, cx);
            cx.emit(HubEvent::TurnFinished);
        }
        if idle {
            self.dispatch_prompt(id, false, cx);
        }
        cx.emit(HubEvent::ThreadChanged(id));
        cx.notify();
    }
}

/// Keep the transcript of group chat `id` among each of its bots', so each
/// can look back through it from any of its conversations.
fn save_group_transcript(s: &Shared, id: u64) {
    let Some(thread) = s.thread(id) else { return };
    let Some(group) = &thread.group else { return };
    // A private chat keeps a transcript of each topic, the latest changing.
    if let Some(bot) = &thread.bot {
        if !group.topics.is_empty() {
            save_topic_transcript(bot, group, group.topics.len() - 1);
        }
        return;
    }
    let name_of = |from: &Option<String>| match from {
        None => "User".to_string(),
        Some(bot) => s.store.bot(bot).map_or_else(|| "(removed bot)".into(), |b| b.handle()),
    };
    let lines: Vec<(String, String)> =
        group.messages.iter().filter(|m| !m.error).map(|m| (name_of(&m.from), m.text.clone())).collect();
    let started = thread.id / 1000;
    let text = bots::transcript(&format!("Group chat: {}", thread.title), started, &lines);
    for bot in &group.bots {
        bots::save_transcript(bot, &bots::transcript_name("group-", id, started), &text);
    }
}

/// Put what bots worked on where it is kept now, once: a private chat's
/// files from before topics (under `threads`, then under the bot's
/// `threads`) into the bot's workspace, and a group chat's from `threads`
/// into the group's, and a bot's memory into its profile, which is written
/// from its settings. A bot's thread works out its folder from its chat as
/// it starts, so any folder stored with one, from before, is dropped.
/// Whether anything stored changed.
fn tidy_bot_folders(store: &mut Store) -> bool {
    let mut changed = false;
    let private: HashSet<u64> = store.threads.iter().filter(|t| t.is_bot_chat() && t.group.is_some()).map(|t| t.id).collect();
    let folders: HashMap<String, Option<std::path::PathBuf>> = store.bots.iter().map(|b| (b.id.clone(), b.folder.clone())).collect();
    for thread in &mut store.threads {
        if thread.member_of.is_some() && thread.machine.is_none() && thread.project.take().is_some() {
            changed = true;
        }
        // A private chat's folder is its bot's.
        if private.contains(&thread.id)
            && let (Some(bot), Some(group)) = (&thread.bot, &mut thread.group)
            && let Some(folder) = folders.get(bot)
            && group.folder != *folder
        {
            group.folder = folder.clone();
            changed = true;
        }
    }
    for thread in &store.threads {
        match (&thread.bot, thread.member_of) {
            (Some(bot), chat) if chat.is_none_or(|c| private.contains(&c)) => {
                let workspace = crate::paths::bot_dir(bot).join("workspace");
                merge_folder(&crate::paths::thread_dir(thread.id), &workspace, thread.id);
                merge_folder(&crate::paths::bot_dir(bot).join("threads").join(thread.id.to_string()), &workspace, thread.id);
            }
            (None, None) if thread.is_group_chat() => {
                if let Some(group) = thread.group.as_ref().and_then(|c| c.group.as_deref()) {
                    let dir = crate::paths::group_dir(group);
                    merge_folder(&crate::paths::thread_dir(thread.id), &dir.join("workspace"), thread.id);
                    move_into_profile(&dir.join("MEMORY.md"), &bots::group_memory_path(group));
                }
            }
            _ => {}
        }
    }
    for bot in &store.bots {
        // Gone once empty.
        let _ = std::fs::remove_dir(crate::paths::bot_dir(&bot.id).join("threads"));
        // Its memory, from beside its profile into it.
        move_into_profile(&crate::paths::bot_dir(&bot.id).join("MEMORY.md"), &bots::memory_path(&bot.id));
        bots::write_profile(bot);
    }
    for group in &store.groups {
        bots::write_group_profile(group, &store.bots);
    }
    changed
}

/// Send the tasks that continue a bot's chat or a group's, as threads, to
/// the bot or the group: those chats run no agent of their own. Whether
/// there were any.
fn retarget_chat_tasks(store: &mut Store) -> bool {
    let mut changed = false;
    for task in &mut store.tasks {
        let Target::Thread(id) = task.target else { continue };
        let Some(thread) = store.threads.iter().find(|t| t.id == id) else { continue };
        let target = match (&thread.bot, thread.group.as_ref().and_then(|c| c.group.clone())) {
            (Some(bot), _) if thread.is_bot_chat() => Target::Bot(bot.clone()),
            (None, Some(group)) if thread.is_group_chat() => Target::Group(group),
            _ => continue,
        };
        task.target = target;
        changed = true;
    }
    changed
}

/// Give each worktree of this device's made before worktrees had ids one,
/// the threads in the same folder the same; it stays where it is. Whether
/// there were any.
fn name_worktrees(store: &mut Store) -> bool {
    let mut named: HashMap<std::path::PathBuf, String> = HashMap::new();
    let mut changed = false;
    for thread in store.threads.iter_mut().filter(|t| t.machine.is_none()) {
        let Some(worktree) = thread.worktree.as_mut().filter(|w| w.id.is_empty()) else { continue };
        worktree.id = named.entry(worktree.path.clone()).or_insert_with(|| crate::ids::new(crate::ids::WORKTREE)).clone();
        changed = true;
    }
    changed
}

/// Move file `old` to `new` in a profile, unless `new` is there already.
fn move_into_profile(old: &std::path::Path, new: &std::path::Path) {
    if !old.is_file() || new.exists() {
        return;
    }
    if let Some(dir) = new.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(err) = std::fs::rename(old, new) {
        eprintln!("codeany: cannot move {} to {}: {err}", old.display(), new.display());
    }
}

/// Make a group of each group chat from before groups were kept apart
/// from their chats, the chat naming it; its folder, kept under the chat's
/// id, goes under the group's. Whether there were any.
fn migrate_groups(store: &mut Store) -> bool {
    let mut made = Vec::new();
    for thread in store.threads.iter_mut().filter(|t| t.is_group_chat()) {
        let Some(chat) = thread.group.as_mut().filter(|c| c.group.is_none()) else { continue };
        let mut group = bots::Group::new(thread.title.clone(), chat.bots.clone(), chat.folder.clone());
        group.created_at = thread.id / 1000;
        chat.group = Some(group.id.clone());
        let (old, new) = (crate::paths::home().join("groups").join(thread.id.to_string()), crate::paths::group_dir(&group.id));
        if old.is_dir() && !new.exists() {
            if let Err(err) = std::fs::rename(&old, &new) {
                eprintln!("codeany: cannot move {} to {}: {err}", old.display(), new.display());
            }
        }
        made.push(group);
    }
    let changed = !made.is_empty();
    store.groups.extend(made);
    changed
}

/// Move what is in folder `from` into `to`; a name `to` has already goes
/// into a folder for `id` there.
fn merge_folder(from: &std::path::Path, to: &std::path::Path, id: u64) {
    let Ok(entries) = std::fs::read_dir(from) else { return };
    let _ = std::fs::create_dir_all(to);
    for entry in entries.flatten() {
        let mut target = to.join(entry.file_name());
        if target.exists() {
            let apart = to.join(format!("from-{id}"));
            let _ = std::fs::create_dir_all(&apart);
            target = apart.join(entry.file_name());
        }
        if let Err(err) = std::fs::rename(entry.path(), &target) {
            eprintln!("codeany: cannot move {} to {}: {err}", entry.path().display(), target.display());
        }
    }
    let _ = std::fs::remove_dir(from);
}

/// Whether bot thread `m` is at work, or has work waiting.
fn at_work(s: &Shared, m: u64) -> bool {
    s.is_busy(m) || s.pending_prompts.contains_key(&m)
}

/// Whether bot thread `m` is due a fresh session: its context has grown
/// large, or gone cold (its prompt cache expired), so the next message
/// would pay for all of it again.
fn worn(s: &Shared, m: u64) -> bool {
    s.thread(m).is_some_and(|t| {
        let large = t.context.is_some_and(|c| c.tokens >= crate::threads::LARGE_CONTEXT_TOKENS);
        let cold = t.last_turn_at().is_some_and(|at| crate::threads::now_secs().saturating_sub(at) >= crate::threads::CACHE_TTL_SECS);
        large || cold
    })
}

/// Write the transcript of topic `ix` of private chat `group` with `bot`.
fn save_topic_transcript(bot: &str, group: &bots::Chat, ix: usize) {
    let Some(topic) = group.topics.get(ix) else { return };
    let end = group.topics.get(ix + 1).map_or(group.messages.len(), |next| next.from).min(group.messages.len());
    let messages = &group.messages[topic.from.min(end)..end];
    let lines: Vec<(String, String)> = messages
        .iter()
        .filter(|m| !m.error)
        .map(|m| ((if m.from.is_some() { "You" } else { "User" }).to_string(), m.text.clone()))
        .collect();
    let title = messages.iter().find(|m| m.from.is_none()).map_or_else(String::new, |m| topic_title(&m.text));
    let started = topic.thread / 1000;
    bots::save_transcript(bot, &bots::transcript_name("", topic.thread, started), &bots::transcript(&title, started, &lines));
}

/// A topic named by the message that opened it.
fn topic_title(text: &str) -> String {
    text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().chars().take(60).collect()
}

/// The topic of private chat `chat` that its messages from `from` on go
/// to, and the prompt that gives them. The current topic, unless the bot
/// asked for a new one or it is worn ([`worn`]), and it is not at work:
/// then a new one, which starts fresh with the chat's last messages.
fn next_topic(s: &mut Shared, chat: u64, me: &Bot, from: usize) -> (u64, String) {
    let Some(thread) = s.thread(chat) else { return (chat, String::new()) };
    let group = thread.group.clone().unwrap_or_default();
    let workspace = thread.workspace.clone();
    let current = group.topics.last().map(|t| t.thread).filter(|m| s.thread(*m).is_some());
    let keep = current.filter(|m| at_work(s, *m) || !(group.new_topic || worn(s, *m)));
    let (member, fresh) = match keep {
        Some(member) => (member, false),
        None => {
            let title = group.messages.get(from).map(|m| topic_title(&m.text)).unwrap_or_default();
            let mut topic = bot_thread(me, format!("{} · {title}", me.name));
            // It works in its chat's workspace.
            topic.project = None;
            topic.member_of = Some(chat);
            topic.workspace = workspace;
            let member = topic.id;
            s.store.threads.push(topic);
            (member, true)
        }
    };
    let from = from.min(group.messages.len());
    let text = bots::chat_prompt(me, &group.messages[..from], &group.messages[from..], fresh);
    if let Some(group) = s.thread_mut(chat).and_then(|t| t.group.as_mut()) {
        if fresh {
            group.topics.push(bots::Topic { thread: member, from });
            group.new_topic = false;
        }
        group.members.insert(me.id.clone(), member);
        group.seen.insert(me.id.clone(), group.messages.len());
    }
    (member, text)
}

/// A bot's private chat, as the user sees it: a group of one, whose
/// topics work in the bot's folder, else its workspace.
fn bot_chat_thread(bot: &Bot) -> Thread {
    let mut thread = bot_thread(bot, bot.name.clone());
    thread.project = None;
    thread.group = Some(bots::Chat { bots: vec![bot.id.clone()], folder: bot.folder.clone(), ..Default::default() });
    thread
}

/// Turn bots' private chats from before topics, each a thread of its own,
/// into topics of one chat per bot, oldest first. Whether any were.
fn migrate_bot_chats(store: &mut Store) -> bool {
    let mut changed = false;
    for bot in store.bots.clone() {
        let mut legacy: Vec<u64> = store
            .threads
            .iter()
            .filter(|t| t.bot.as_deref() == Some(&bot.id) && t.member_of.is_none() && t.group.is_none())
            .map(|t| t.id)
            .collect();
        if legacy.is_empty() {
            continue;
        }
        changed = true;
        legacy.sort();
        let existing = store.threads.iter().find(|t| t.is_bot_chat() && t.group.is_some() && t.bot.as_deref() == Some(&bot.id));
        let chat = match existing {
            Some(chat) => chat.id,
            None => {
                let mut chat = bot_chat_thread(&bot);
                let newest = legacy.last().and_then(|id| store.threads.iter().find(|t| t.id == *id));
                chat.workspace = newest.and_then(|t| t.workspace.clone()).or_else(|| store.bot_workspace(&bot).map(|w| w.id.clone()));
                chat.updated_at = 0;
                let id = chat.id;
                store.threads.insert(0, chat);
                id
            }
        };
        for id in legacy {
            let Some(ix) = store.threads.iter().position(|t| t.id == id) else { continue };
            if store.threads[ix].items.is_empty() {
                let thread = store.threads.remove(ix);
                delete_thread_files(&thread);
                let _ = std::fs::remove_dir_all(crate::paths::bot_dir(&bot.id).join("threads").join(id.to_string()));
                continue;
            }
            let thread = &mut store.threads[ix];
            let messages = chat_messages(&thread.items, &bot.id, id, thread.updated_at);
            thread.member_of = Some(chat);
            thread.title = format!("{} · {}", bot.name, thread.title);
            let updated = thread.updated_at;
            let Some(chat) = store.threads.iter_mut().find(|t| t.id == chat) else { continue };
            chat.updated_at = chat.updated_at.max(updated);
            let Some(group) = chat.group.as_mut() else { continue };
            group.topics.push(bots::Topic { thread: id, from: group.messages.len() });
            group.messages.extend(messages);
            group.members.insert(bot.id.clone(), id);
            group.seen.insert(bot.id.clone(), group.messages.len());
        }
        if let Some(group) = store.threads.iter().find(|t| t.id == chat).and_then(|t| t.group.as_ref()) {
            for ix in 0..group.topics.len() {
                save_topic_transcript(&bot.id, group, ix);
            }
        }
    }
    changed
}

/// The messages of a thread with `bot` written in `thread`: each of the
/// user's, and what the bot answered it.
fn chat_messages(items: &[ChatItem], bot: &str, thread: u64, updated: u64) -> Vec<GroupMessage> {
    let starts: Vec<usize> = items.iter().enumerate().filter(|(_, i)| matches!(i, ChatItem::User(_))).map(|(ix, _)| ix).collect();
    let mut messages = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let turn = &items[start..starts.get(n + 1).copied().unwrap_or(items.len())];
        let ChatItem::User(said) = &turn[0] else { continue };
        let at = turn
            .iter()
            .find_map(|i| match i {
                ChatItem::TurnEnd { at, .. } => *at,
                _ => None,
            })
            .unwrap_or(updated);
        let mut user = GroupMessage::user(said.text.clone(), said.images.clone());
        user.at = at;
        messages.push(user);
        let mut reply = match turn_answer(turn) {
            (Some(text), _) => GroupMessage::bot(bot, text, false),
            (None, Some(error)) => GroupMessage::bot(bot, error, true),
            (None, None) => continue,
        };
        reply.at = at;
        reply.thread = Some(thread);
        messages.push(reply);
    }
    messages
}

/// A new thread for `bot` to work in.
fn bot_thread(bot: &Bot, title: String) -> Thread {
    let mut thread = Thread::new(bot.folder.clone(), bot.agent.clone(), bot.access.clone());
    thread.title = title;
    thread.model = bot.model.clone();
    thread.effort = bot.effort.clone();
    thread.bot = Some(bot.id.clone());
    thread
}

/// What the last turn of `items` answered: the text after its last step of
/// work (or its last text, when it ended on a step), and its error, if any.
fn turn_answer(items: &[ChatItem]) -> (Option<String>, Option<String>) {
    let start = items.iter().rposition(|i| matches!(i, ChatItem::User(_))).map_or(0, |ix| ix + 1);
    let turn = &items[start..];
    let error = turn.iter().rev().find_map(|i| match i {
        ChatItem::Error(e) => Some(e.clone()),
        _ => None,
    });
    let last_work = turn.iter().rposition(|i| matches!(i, ChatItem::Tool { .. } | ChatItem::Approval { .. }));
    let after: Vec<&str> = turn
        .iter()
        .skip(last_work.map_or(0, |ix| ix + 1))
        .filter_map(|i| match i {
            ChatItem::Assistant(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let text = if after.is_empty() {
        turn.iter().rev().find_map(|i| match i {
            ChatItem::Assistant(text) => Some(text.clone()),
            _ => None,
        })
    } else {
        Some(after.join("\n\n"))
    };
    (text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()), error)
}

#[cfg(test)]
mod bot_tests {
    // Not `super::*`: gpui's `test` attribute would shadow the standard one.
    use super::{ChatItem, chat_messages, merge_folder, turn_answer};

    #[test]
    fn a_folder_merges_into_another_keeping_both_of_a_name() {
        let root = std::env::temp_dir().join(format!("codeany-merge-{}", std::process::id()));
        let (from, to) = (root.join("from"), root.join("to"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("a.md"), "new").unwrap();
        std::fs::write(from.join("b.md"), "b").unwrap();
        std::fs::write(to.join("a.md"), "old").unwrap();
        merge_folder(&from, &to, 7);
        assert!(!from.exists());
        assert_eq!(std::fs::read_to_string(to.join("a.md")).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(to.join("from-7").join("a.md")).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(to.join("b.md")).unwrap(), "b");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_thread_of_its_own_becomes_the_chats_messages() {
        let items = vec![
            ChatItem::User("hi".into()),
            ChatItem::Assistant("hello".into()),
            ChatItem::TurnEnd { ms: None, at: Some(5) },
            ChatItem::User("and?".into()),
            ChatItem::Error("no credit".into()),
        ];
        let messages = chat_messages(&items, "b", 7, 9);
        let shape: Vec<(bool, &str, bool, u64, Option<u64>)> =
            messages.iter().map(|m| (m.from.is_some(), m.text.as_str(), m.error, m.at, m.thread)).collect();
        assert_eq!(
            shape,
            vec![
                (false, "hi", false, 5, None),
                (true, "hello", false, 5, Some(7)),
                (false, "and?", false, 9, None),
                (true, "no credit", true, 9, Some(7)),
            ]
        );
    }

    #[test]
    fn a_turn_answers_with_the_text_after_its_work() {
        let tool = ChatItem::Tool {
            id: "1".into(),
            title: "Read".into(),
            detail: None,
            path: None,
            output: None,
            status: crate::threads::ToolStatus::Done,
            code: None,
            images: Vec::new(),
        };
        let items = vec![
            ChatItem::User("old".into()),
            ChatItem::Assistant("old answer".into()),
            ChatItem::User("new".into()),
            ChatItem::Assistant("Let me look.".into()),
            tool.clone(),
            ChatItem::Assistant("Found it".into()),
            ChatItem::Assistant("twice".into()),
            ChatItem::TurnEnd { ms: None, at: None },
        ];
        assert_eq!(turn_answer(&items), (Some("Found it\n\ntwice".into()), None));
        let items = vec![ChatItem::User("q".into()), ChatItem::Assistant("thinking aloud".into()), tool];
        assert_eq!(turn_answer(&items).0.as_deref(), Some("thinking aloud"));
        let items = vec![ChatItem::User("q".into()), ChatItem::Error("no credit".into())];
        assert_eq!(turn_answer(&items), (None, Some("no credit".into())));
    }
}
