//! What every main window shares: the threads and settings (`Store`), the
//! agl sessions driving turns, the messages waiting to be sent, and the
//! account's other devices. One per app; each window's `AgentPanel` is a
//! view of it, showing a workspace of its own.

use std::{
    cell::{Ref, RefCell, RefMut},
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
    ops::Range,
};

use agl::protocol::{AgentEvent, AgentInfo, BackgroundTask};
use futures::StreamExt as _;

use crate::rt::{self, Cx, Task};
use crate::{
    agl_bridge::{self, SessionOptions},
    bots::{self, Bot, GroupMessage},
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
/// How often background thread housekeeping (auto-archive & idle compaction) runs.
const HOUSEKEEPING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
/// Brief startup delay before the first housekeeping pass runs.
const HOUSEKEEPING_INITIAL_DELAY: std::time::Duration = std::time::Duration::from_secs(15);
/// A run with no end after this long is given up on, so its task runs again.
const TASK_RUN_TIMEOUT_SECS: i64 = 24 * 60 * 60;

/// A thread's live agl session, for its current agent.
pub struct Session {
    pub id: String,
    pub agent: String,
    /// The nex device the session runs on; `None` is this machine.
    pub machine: Option<String>,
    pub features: Vec<String>,
    _events: Task<()>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub enum PromptState {
    Waiting,
    Sending,
    Accepted { queued: bool },
    Failed(String),
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct PendingPrompt {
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
pub struct View {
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

/// Maximum number of remote thread transcripts kept loaded in memory at once.
const REMOTE_CACHE_MAX_THREADS: usize = 20;
/// Maximum approximate bytes of remote thread transcripts kept in memory.
const REMOTE_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Expected remote transcript metadata for a thread owned by another device
/// whose `items` have not been loaded yet (or were evicted to cap memory).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteTranscript {
    pub len: usize,
    pub content: u64,
}

fn estimate_items_bytes(items: &[crate::threads::ChatItem]) -> usize {
    use crate::threads::ChatItem;
    items
        .iter()
        .map(|item| {
            64 + match item {
                ChatItem::User(m) => {
                    m.text.len() + m.images.iter().map(|p| p.as_os_str().len()).sum::<usize>()
                }
                ChatItem::Assistant(s) | ChatItem::Thinking(s) | ChatItem::Error(s) => s.len(),
                ChatItem::Tool { id, title, detail, path, output, code, images, .. } => {
                    id.len()
                        + title.len()
                        + detail.as_ref().map_or(0, String::len)
                        + path.as_ref().map_or(0, |p| p.as_os_str().len())
                        + output.as_ref().map_or(0, String::len)
                        + code.as_ref().map_or(0, String::len)
                        + images.iter().map(|p| p.as_os_str().len()).sum::<usize>()
                }
                ChatItem::Approval { request_id, title, detail, options, decision } => {
                    request_id.len()
                        + title.len()
                        + detail.as_ref().map_or(0, String::len)
                        + options.iter().map(String::len).sum::<usize>()
                        + decision.as_ref().map_or(0, String::len)
                }
                ChatItem::Question { request_id, questions, answers, resolved_by } => {
                    request_id.len()
                        + questions
                            .iter()
                            .map(|q| {
                                q.id.len()
                                    + q.prompt.len()
                                    + q.options.iter().map(|o| o.label.len()).sum::<usize>()
                            })
                            .sum::<usize>()
                        + answers
                            .as_ref()
                            .map_or(0, |m| m.iter().map(|(k, v)| k.len() + v.iter().map(String::len).sum::<usize>()).sum())
                        + resolved_by.as_ref().map_or(0, String::len)
                }
                ChatItem::Plan(entries) => {
                    entries.iter().map(|e| e.content.len() + e.status.len() + 16).sum()
                }
                ChatItem::Handoff { from_agent, from_label, to_agent, to_label } => {
                    from_agent.len() + from_label.len() + to_agent.len() + to_label.len()
                }
                ChatItem::TurnEnd { .. } => 0,
            }
        })
        .sum()
}

pub struct Shared {
    pub store: Store,
    pub sessions: HashMap<u64, Session>,
    pub running: HashSet<u64>,
    /// Threads whose active turn was cleanly paused because an interactive
    /// authorization/setup card popped up and needs user action first.
    pub paused_for_card: HashSet<u64>,
    /// A member's started turn and the index of its first user message. Queued prompts
    /// and background work after a turn ends never point to an earlier transcript.
    pub member_turns: HashMap<u64, (String, usize)>,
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
    pub remote_steer: HashSet<u64>,
    /// Each thread's background tasks, as its agent last reported them
    /// (here, or through its owner).
    pub tasks: HashMap<u64, Vec<BackgroundTask>>,
    /// Ended tasks are shown until the next message: when it was sent.
    pub tasks_seen_at: HashMap<u64, u64>,
    /// This device's threads: the turns that ended last, for the devices
    /// that sent them.
    recent_ends: HashMap<u64, VecDeque<live::Ended>>,
    /// How many more replies the bots of each group chat may set off in one
    /// another before the user writes again, by group thread.
    group_hops: HashMap<u64, u32>,
    /// Queued targets waiting their turn in a sequential group turn.
    group_queue: HashMap<u64, VecDeque<agc_core::RouteTarget>>,
    /// Global bot availability / circuit-breaker state shared across groups.
    bot_health: HashMap<String, agc_core::MemberHealth>,
    /// Acting leaders that already failed during the current user turn's planning phase.
    group_planning_tried: HashMap<u64, Vec<String>>,
    /// Whether an in-flight member thread turn has silent `<agc-plan>` planning rights.
    group_turn_can_plan: HashMap<u64, bool>,
    /// Snapshot of a member's `seen` index before its turn started (for silent plan rewind / failover).
    group_seen_backup: HashMap<u64, usize>,
    /// Member threads whose group switched working folders while they were busy:
    /// retired as soon as their in-flight turn ends so the next turn starts fresh in the new folder.
    stale_members: HashSet<u64>,
    /// In-flight private peer exchanges initiated by an active member thread turn (keyed by member thread id).
    pub active_peer_exchanges: HashMap<u64, Vec<bots::PeerExchange>>,
    /// Cancellation tokens for in-flight cloud agent turns (e.g. FastClaw).
    cloud_cancels: HashMap<u64, tokio_util::sync::CancellationToken>,
    /// Client-side mirrors of server-owned `group_queue` and `cloud_cancels` keys
    /// (populated from `desktop_core::Snapshot` so desktop-side `is_idle()` matches).
    pub client_group_queued: HashSet<u64>,
    pub client_cloud_running: HashSet<u64>,
    /// Remote threads whose metadata is in memory but whose transcript `items`
    /// have not been fetched yet (or were evicted to cap memory).
    pub unloaded_remote: HashMap<u64, RemoteTranscript>,
    /// Remote threads currently fetching their transcript on demand.
    pub loading_remote: HashSet<u64>,
    /// Remote threads whose last on-demand transcript fetch failed after retries.
    pub load_errors: HashMap<u64, String>,
    /// Loaded remote transcripts: `(access_tick, approx_bytes)` for LRU eviction.
    remote_lru: HashMap<u64, (u64, usize)>,
    lru_tick: u64,
    /// The remote thread most recently opened/requested by a desktop view.
    last_requested_remote: Option<u64>,
    /// Last turn timestamp (`TurnEnd.at`) for which proactive `BeforeCacheExpires`
    /// idle compaction was already dispatched, keyed by thread id.
    idle_compacted_turn: HashMap<u64, u64>,
}

impl Shared {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            sessions: HashMap::new(),
            running: HashSet::new(),
            paused_for_card: HashSet::new(),
            member_turns: HashMap::new(),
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
            group_hops: HashMap::new(),
            group_queue: HashMap::new(),
            bot_health: HashMap::new(),
            group_planning_tried: HashMap::new(),
            group_turn_can_plan: HashMap::new(),
            group_seen_backup: HashMap::new(),
            stale_members: HashSet::new(),
            active_peer_exchanges: HashMap::new(),
            cloud_cancels: HashMap::new(),
            client_group_queued: HashSet::new(),
            client_cloud_running: HashSet::new(),
            unloaded_remote: HashMap::new(),
            loading_remote: HashSet::new(),
            load_errors: HashMap::new(),
            remote_lru: HashMap::new(),
            lru_tick: 0,
            last_requested_remote: None,
            idle_compacted_turn: HashMap::new(),
        }
    }

    /// Whether remote thread `id` has metadata in memory without its transcript loaded.
    pub fn is_remote_unloaded(&self, id: u64) -> bool {
        self.unloaded_remote.contains_key(&id)
    }

    /// Whether a thread has content to show in lists, matching [`crate::live`]'s
    /// cross-device visibility rule: bot chats, threads with transcript items,
    /// active/pending turns, or unloaded remote transcripts.
    pub fn is_visible_thread(&self, thread: &Thread) -> bool {
        thread.is_bot_space()
            || !thread.items.is_empty()
            || self.running.contains(&thread.id)
            || self.pending_prompts.contains_key(&thread.id)
            || self.is_remote_unloaded(thread.id)
    }

    fn is_current_tab(&self, id: u64) -> bool {
        let target = self.parent_chat(id).unwrap_or(id);
        self.store.tabs.iter().any(|set| set.current() == Some(id) || set.current() == Some(target))
    }

    fn touch_remote_lru(&mut self, id: u64, approx_bytes: usize) {
        self.lru_tick = self.lru_tick.wrapping_add(1);
        let tick = self.lru_tick;
        self.remote_lru.insert(id, (tick, approx_bytes));
    }

    /// Evict the least-recently-used remote transcripts (clearing `items` while
    /// keeping metadata) until both thread count and byte budget fit within limits.
    fn evict_remote_transcripts(&mut self, max_threads: usize, max_bytes: usize) -> Vec<u64> {
        let mut evicted = Vec::new();
        loop {
            let total_threads = self.remote_lru.len();
            let total_bytes: usize = self.remote_lru.values().map(|(_, b)| *b).sum();
            if total_threads <= max_threads && total_bytes <= max_bytes {
                break;
            }
            let victim = self
                .remote_lru
                .iter()
                .filter(|(id, _)| {
                    !self.running.contains(*id)
                        && !self.loading_remote.contains(*id)
                        && !self.outbox.contains_key(*id)
                        && !self.is_shown(**id)
                        && !self.is_current_tab(**id)
                        && self.last_requested_remote != Some(**id)
                })
                .min_by_key(|(_, (tick, _))| *tick)
                .map(|(id, _)| *id);
            let Some(id) = victim else { break };
            self.remote_lru.remove(&id);
            if let Some(thread) = self.thread_mut(id) {
                let len = thread.items.len();
                if len > 0 {
                    let content = crate::sync::content_hash(&thread.items);
                    thread.items.clear();
                    thread.items.shrink_to_fit();
                    self.unloaded_remote.insert(id, RemoteTranscript { len, content });
                    evicted.push(id);
                }
            }
        }
        evicted
    }

    pub fn thread(&self, id: u64) -> Option<&Thread> {
        self.store.threads.iter().find(|t| t.id == id)
    }

    pub fn thread_mut(&mut self, id: u64) -> Option<&mut Thread> {
        self.store.threads.iter_mut().find(|t| t.id == id)
    }

    /// The thread's live agl session for its current agent and runner machine, if open.
    pub fn live_agl_session(&self, id: u64) -> Option<&Session> {
        let thread = self.thread(id)?;
        let agent_machine = thread.effective_agent_machine();
        self.sessions
            .get(&id)
            .filter(|s| s.agent == thread.agent && s.machine == agent_machine)
    }

    /// A private chat owns the choices shown in its composer. Its current
    /// topic may still be finishing a turn with the previous choices.
    fn changed_private_chat(&self, id: u64) -> Option<&Thread> {
        let topic = self.thread(id)?;
        let chat = self.thread(topic.member_of?).filter(|chat| chat.is_bot_chat() && chat.bot == topic.bot)?;
        (topic.agent != chat.agent || topic.model != chat.model || topic.effort != chat.effort || topic.access != chat.access)
            .then_some(chat)
    }

    fn sync_private_topic(&mut self, id: u64) -> bool {
        let Some(chat) = self.changed_private_chat(id) else { return false };
        let (agent, model, effort, access) = (chat.agent.clone(), chat.model.clone(), chat.effort.clone(), chat.access.clone());
        let topic = self.thread_mut(id).expect("the topic was found");
        set_bot_model(topic, &agent, &model);
        topic.effort = effort;
        topic.access = access;
        true
    }

    pub fn can_steer(&self, id: u64) -> bool {
        self.running.contains(&id)
            // A scheduled prompt requesting a fresh session waits until the current turn is idle.
            && self.pending_prompts.get(&id).and_then(VecDeque::front).is_none_or(|p| !p.message.fresh)
            && self.changed_private_chat(id).is_none()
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
            member_turn: self.member_turns.get(&id).cloned(),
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

    /// Local/all group thread IDs that currently have queued sequential bot targets.
    pub fn active_group_queues(&self) -> HashSet<u64> {
        self.group_queue
            .iter()
            .filter_map(|(&id, q)| (!q.is_empty()).then_some(id))
            .collect()
    }

    /// Thread IDs that currently have an in-flight cloud bot turn (FastClaw / Grok Bot).
    pub fn active_cloud_turns(&self) -> HashSet<u64> {
        self.cloud_cancels.keys().copied().collect()
    }

    /// Whether no local agent turn, queued prompt, bot reply, sequential group
    /// queue, cloud bot turn, background task, peer exchange, or scheduled task
    /// is currently active on this device.
    /// Remote threads mirrored from other devices do not count as local work.
    pub fn is_idle(&self) -> bool {
        let is_local = |id: u64| self.thread(id).is_some_and(|t| t.machine.is_none());
        !self.running.iter().any(|&id| is_local(id))
            && !self
                .pending_prompts
                .iter()
                .any(|(&id, q)| !q.is_empty() && is_local(id))
            && !self.member_turns.keys().any(|&id| is_local(id))
            && !self
                .group_queue
                .iter()
                .any(|(&id, q)| !q.is_empty() && is_local(id))
            && !self.cloud_cancels.keys().any(|&id| is_local(id))
            && !self.client_group_queued.iter().any(|&id| is_local(id))
            && !self.client_cloud_running.iter().any(|&id| is_local(id))
            && self.task_runs.is_empty()
            && !self.store.tasks.iter().any(|task| {
                task.device.is_none() && task.last_status == crate::tasks::RunStatus::Running
            })
            && !self
                .tasks
                .iter()
                .any(|(&id, list)| is_local(id) && list.iter().any(BackgroundTask::running))
            && !self
                .active_peer_exchanges
                .iter()
                .any(|(&id, list)| !list.is_empty() && is_local(id))
    }

    /// The bots of group chat `id` at work on an answer, by bot id.
    pub fn group_busy(&self, id: u64) -> Vec<String> {
        self.thread(id)
            .and_then(|t| t.group.as_ref())
            .map(|g| {
                g.bots
                    .iter()
                    .filter(|b| g.members.get(*b).is_some_and(|m| at_work(self, *m)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn bot_reply_turn(&self, chat: u64, message: &GroupMessage) -> Option<(u64, Range<usize>)> {
        let member = self.thread(message.thread?)?;
        let work = message.work.clone()?;
        let items = member.items.get(work.clone())?;
        (member.member_of == Some(chat) && member.bot.as_ref()? == message.from.as_ref()?
            && matches!(items.first(), Some(ChatItem::User(_))))
            .then_some((member.id, work))
    }

    pub fn bot_active_turn(&self, chat: u64, bot: &str) -> Option<(u64, Range<usize>)> {
        let id = *self.thread(chat)?.group.as_ref()?.members.get(bot)?;
        let member = self.thread(id)?;
        let (_, start) = self.member_turns.get(&id)?;
        (member.member_of == Some(chat) && member.bot.as_deref() == Some(bot)
            && matches!(member.items.get(*start), Some(ChatItem::User(_))))
            .then_some((id, *start..member.items.len()))
    }

    /// The conversation a user opens for `id`: its parent bot/group chat when
    /// `id` is a hidden member/topic thread.
    pub fn parent_chat(&self, id: u64) -> Option<u64> {
        self.thread(id).and_then(|t| t.member_of)
    }

    /// Whether some window shows thread `id`, or its parent bot/group chat.
    pub fn is_shown(&self, id: u64) -> bool {
        let target = self.parent_chat(id).unwrap_or(id);
        self.views.values().any(|v| v.active == Some(id) || v.active == Some(target))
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
            && crate::live::reach(machine) != crate::live::Reach::Connected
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

    /// Whether `machine` is the active route for a thread currently tagged with
    /// another non-SSH route `old` (e.g. a workspace already moved from `peer:…`
    /// to `dev_…`, or the two routes are the same paired device and `old` no
    /// longer owns any workspace here).
    fn route_owned_by(&self, old: &str, machine: &str, thread_workspace: Option<&str>) -> bool {
        if old == machine || crate::ssh::is_ssh(old) || crate::ssh::is_ssh(machine) {
            return false;
        }
        if let Some(ws_id) = thread_workspace
            && self.store.workspaces.iter().any(|w| w.id == ws_id && w.device.as_deref() == Some(machine))
        {
            return true;
        }
        if !crate::peer::same_device(old, machine) {
            return false;
        }
        let old_owns_ws = self.store.workspaces.iter().any(|w| w.device.as_deref() == Some(old));
        let new_owns_ws = self.store.workspaces.iter().any(|w| w.device.as_deref() == Some(machine));
        !old_owns_ws
            && (new_owns_ws
                || crate::remote::cached_devices()
                    .iter()
                    .any(|d| d.id == machine && !d.is_self))
    }

    /// Re-home mirrored records from superseded route `from` onto `to` so
    /// existing threads, bots, groups, and tasks remain attached to their
    /// workspace when a device switches between `peer:…` and `dev_…`.
    /// Returns `(migrated_thread_ids, tasks_changed)`.
    fn migrate_route(&mut self, from: &str, to: &str, to_name: Option<&str>) -> (Vec<u64>, bool) {
        if from == to || crate::ssh::is_ssh(from) {
            return (Vec::new(), false);
        }
        let mut moved_threads = Vec::new();
        for thread in &mut self.store.threads {
            if thread.machine.as_deref() == Some(from) {
                thread.machine = Some(to.to_string());
                if let Some(name) = to_name {
                    thread.machine_name = Some(name.to_string());
                }
                live::migrate(from, to, thread.id);
                moved_threads.push(thread.id);
            }
        }
        let existing_bots: HashSet<String> = self
            .store
            .bots
            .iter()
            .filter(|b| b.device.as_deref() == Some(to))
            .map(|b| b.id.clone())
            .collect();
        self.store
            .bots
            .retain(|b| !(b.device.as_deref() == Some(from) && existing_bots.contains(&b.id)));
        for bot in &mut self.store.bots {
            if bot.device.as_deref() == Some(from) {
                bot.device = Some(to.to_string());
            }
        }
        let existing_groups: HashSet<String> = self
            .store
            .groups
            .iter()
            .filter(|g| g.device.as_deref() == Some(to))
            .map(|g| g.id.clone())
            .collect();
        self.store
            .groups
            .retain(|g| !(g.device.as_deref() == Some(from) && existing_groups.contains(&g.id)));
        for group in &mut self.store.groups {
            if group.device.as_deref() == Some(from) {
                group.device = Some(to.to_string());
            }
        }
        let existing_tasks: HashSet<String> = self
            .store
            .tasks
            .iter()
            .filter(|t| t.device.as_deref() == Some(to))
            .map(|t| t.id.clone())
            .collect();
        let tasks_before = self.store.tasks.len();
        self.store
            .tasks
            .retain(|t| !(t.device.as_deref() == Some(from) && existing_tasks.contains(&t.id)));
        let mut tasks_changed = self.store.tasks.len() != tasks_before;
        for task in &mut self.store.tasks {
            if task.device.as_deref() == Some(from) {
                task.device = Some(to.to_string());
                task.context.machine = Some(to.to_string());
                if let Some(name) = to_name {
                    task.context.machine_name = Some(name.to_string());
                }
                tasks_changed = true;
            }
        }
        (moved_threads, tasks_changed)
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
        crate::sync::saved_bots(&this.s().store.bots, &this.s().store.groups);
        this.schedule_publish(cx);
        if this.s().store.bots.iter().any(|bot| bot.device.is_none() && bot.agent.is_empty()) {
            this.detect_agents(None, cx);
        }
    });
    model
}

/// The biggest file sent along with a message to another device.
const MAX_UPLOAD: u64 = 25 * 1024 * 1024;

/// Resolve attachments so every path in `paths` lives on `target_machine`
/// (`None` = this machine). Files already on `target_machine` pass straight
/// through; files from this machine or another remote device are copied over.
pub(crate) async fn resolve_attachments_for_target(
    target_machine: Option<&str>,
    paths: &[std::path::PathBuf],
    sources: &std::collections::HashMap<std::path::PathBuf, String>,
) -> Result<Vec<std::path::PathBuf>, String> {
    use base64::Engine as _;
    let mut resolved = Vec::with_capacity(paths.len());
    for path in paths {
        let src = sources.get(path).map(String::as_str);
        // Already on the target machine: keep its exact path without copying.
        if src == target_machine {
            resolved.push(path.clone());
            continue;
        }
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();

        // Read bytes from source (local disk or another remote device).
        let (bytes, local_copy): (Vec<u8>, Option<std::path::PathBuf>) = match src {
            None => {
                let too_big = std::fs::metadata(path).map(|m| m.len() > MAX_UPLOAD).unwrap_or(false);
                if too_big {
                    return Err(tf("{name} is too large to send to another device (25 MB at most)", &[("name", name)]));
                }
                let bytes = std::fs::read(path).map_err(|err| format!("{}: {err}", path.display()))?;
                (bytes, Some(path.clone()))
            }
            Some(src_machine) => {
                let file = agl_bridge::backend(Some(src_machine))
                    .call("fs.read", serde_json::json!({ "path": path }))
                    .await
                    .map_err(|err| format!("{}: {err:#}", t("Could not read file")))?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(file["content_base64"].as_str().unwrap_or_default())
                    .map_err(|err| err.to_string())?;
                if bytes.len() as u64 > MAX_UPLOAD {
                    return Err(tf("{name} is too large to send to another device (25 MB at most)", &[("name", name)]));
                }
                (bytes, None)
            }
        };

        // Deliver bytes to target_machine (`None` = save locally in images dir).
        let Some(machine) = target_machine else {
            let dir = crate::paths::images();
            let _ = std::fs::create_dir_all(&dir);
            let safe_name = if name.is_empty() { "attachment".to_string() } else { name };
            let dest = dir.join(format!("{}-{safe_name}", uuid::Uuid::new_v4().simple()));
            std::fs::write(&dest, &bytes).map_err(|err| format!("{}: {err}", dest.display()))?;
            resolved.push(dest);
            continue;
        };

        // A server with no CodeAny to take the file: it goes over SSH.
        if crate::ssh::is_ssh(machine) && !crate::ssh::keeps_own(machine) {
            let (upload_path, cleanup) = match local_copy {
                Some(p) => (p, None),
                None => {
                    let temp = std::env::temp_dir().join(format!(
                        "codeany-xfer-{}-{}",
                        uuid::Uuid::new_v4().simple(),
                        if name.is_empty() { "file" } else { &name }
                    ));
                    std::fs::write(&temp, &bytes).map_err(|err| err.to_string())?;
                    (temp.clone(), Some(temp))
                }
            };
            let remote = crate::ssh::upload(machine, &upload_path)
                .await
                .map_err(|err| format!("{}: {err:#}", t("Could not send the attachment to the other device")));
            if let Some(temp) = cleanup {
                let _ = std::fs::remove_file(temp);
            }
            resolved.push(remote?);
            continue;
        }
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        let reply = agl_bridge::backend_for(Some(machine), crate::sync::SERVICE)
            .call("files.put", serde_json::json!({ "name": name, "data": data }))
            .await
            .map_err(|err| format!("{}: {err:#}", t("Could not send the attachment to the other device")))?;
        let remote = reply["path"].as_str().ok_or_else(|| t("Could not send the attachment to the other device").to_string())?;
        resolved.push(std::path::PathBuf::from(remote));
    }
    Ok(resolved)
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
        let dropped_empty = store.drop_empty_threads();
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
        let merged_tabs = store.merge_workspace_tabs();
        let backfilled_created = store.backfill_created_at();

        let migrated =
            migrate_bot_chats(&mut store) | ensure_bot_greetings(&mut store) | link_historical_bot_work(&mut store) | migrate_groups(&mut store) | name_worktrees(&mut store) | retarget_chat_tasks(&mut store);
        if tidy_bot_folders(&mut store) || migrated || dropped_empty || merged_tabs || backfilled_created {
            store.save();
        }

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

        // Auto-archive inactive threads and proactively compact idle Claude threads.
        cx.spawn(async move |this, cx| {
            rt::sleep(HOUSEKEEPING_INITIAL_DELAY).await;
            loop {
                if this
                    .update(cx, |this, cx| {
                        this.sweep_auto_archive(cx);
                        this.sweep_idle_compaction(cx);
                    })
                    .is_err()
                {
                    break;
                }
                rt::sleep(HOUSEKEEPING_INTERVAL).await;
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
                if machine.is_none() {
                    this.configure_pending_bots(cx);
                    std::thread::spawn(crate::cli_install::sync_skills_links_auto);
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
    pub fn enqueue(&mut self, id: u64, mut message: UserMessage, cx: &mut Cx<Self>) -> String {
        // Tasks that ended before this message have been seen.
        self.sm().tasks_seen_at.insert(id, agl::protocol::now_ms());
        let owner = self.s().remote_owner(id);
        if let Some(machine) = owner {
            return self.enqueue_remote(id, machine, message, cx);
        }
        let unarchived = {
            let mut s = self.sm();
            s.thread_mut(id).is_some_and(Thread::resume_from_message)
        };
        if message.compact_first {
            message.compact_first = false;
            if !message.text.trim().eq_ignore_ascii_case("/compact") {
                let compact = PendingPrompt::new(UserMessage::from("/compact"));
                self.sm().pending_prompts.entry(id).or_default().push_back(compact);
            }
        }
        let pending = PendingPrompt::new(message);
        let turn_id = pending.turn_id.clone();
        self.sm().pending_prompts.entry(id).or_default().push_back(pending);
        self.dispatch_prompt(id, false, cx);
        self.s().store.save();
        if unarchived {
            cx.emit(HubEvent::ThreadChanged(id));
            cx.notify();
        }
        turn_id
    }

    /// Archive local threads that have been inactive longer than
    /// `store.auto_archive_days`, skipping anything busy, viewed, exempt, or
    /// bound to an enabled scheduled task.
    pub(crate) fn sweep_auto_archive(&mut self, cx: &mut Cx<Self>) -> Vec<u64> {
        self.sweep_auto_archive_at(crate::threads::now_secs(), cx)
    }

    pub(crate) fn sweep_auto_archive_at(&mut self, now: u64, cx: &mut Cx<Self>) -> Vec<u64> {
        let archived: Vec<u64> = {
            let mut s = self.sm();
            let Some(days) = s.store.auto_archive_days.filter(|&d| d > 0) else {
                return Vec::new();
            };
            let cutoff_secs = u64::from(days).saturating_mul(24 * 60 * 60);
            let task_threads: HashSet<u64> = s
                .store
                .tasks
                .iter()
                .filter(|task| task.enabled)
                .filter_map(|task| match task.target {
                    Target::Thread(tid) => Some(tid),
                    _ => None,
                })
                .collect();
            let candidates: Vec<(u64, u64)> = s
                .store
                .threads
                .iter()
                .filter(|t| {
                    crate::threads::kept_here(t.machine.as_deref())
                        && !t.settled
                        && !t.auto_archive_exempt
                        && !t.is_bot_space()
                        && !t.items.is_empty()
                        && !s.running.contains(&t.id)
                        && !s.pending_prompts.contains_key(&t.id)
                        && !s.client_cloud_running.contains(&t.id)
                        && !s.cloud_cancels.contains_key(&t.id)
                        && !s.has_running_task(t.id)
                        && !t.has_pending_approval()
                        && !task_threads.contains(&t.id)
                        && !s.is_shown(t.id)
                        && now.saturating_sub(t.last_activity_at()) >= cutoff_secs
                })
                .map(|t| (t.id, t.last_activity_at()))
                .collect();
            if candidates.is_empty() {
                return Vec::new();
            }
            let ids: HashSet<u64> = candidates.iter().map(|&(id, _)| id).collect();
            for (id, activity_at) in &candidates {
                if let Some(thread) = s.thread_mut(*id) {
                    thread.settled = true;
                    thread.settled_at = Some(*activity_at);
                }
                if let Some(session) = s.sessions.remove(id) {
                    agl_bridge::backend(session.machine.as_deref()).close(session.id);
                }
            }
            for set in &mut s.store.tabs {
                set.retain_threads(|tid| !ids.contains(&tid));
            }
            s.store.save();
            candidates.into_iter().map(|(id, _)| id).collect()
        };
        for &id in &archived {
            cx.emit(HubEvent::ThreadChanged(id));
        }
        cx.notify();
        archived
    }

    /// When `IdleCompaction::BeforeCacheExpires` is active, proactively run
    /// `/compact` on warm, idle Claude threads over 200k tokens ~2 minutes
    /// before their prompt cache expires.
    pub(crate) fn sweep_idle_compaction(&mut self, cx: &mut Cx<Self>) -> Vec<u64> {
        self.sweep_idle_compaction_at(crate::threads::now_secs(), cx)
    }

    pub(crate) fn sweep_idle_compaction_at(&mut self, now: u64, cx: &mut Cx<Self>) -> Vec<u64> {
        let targets: Vec<(u64, u64)> = {
            let s = self.s();
            if s.store.idle_compaction != crate::threads::IdleCompaction::BeforeCacheExpires {
                return Vec::new();
            }
            s.store
                .threads
                .iter()
                .filter_map(|t| {
                    if !crate::threads::kept_here(t.machine.as_deref())
                        || t.settled
                        || t.is_bot_space()
                        || s.running.contains(&t.id)
                        || s.pending_prompts.contains_key(&t.id)
                        || s.client_cloud_running.contains(&t.id)
                        || s.cloud_cancels.contains_key(&t.id)
                        || s.has_running_task(t.id)
                        || t.has_pending_approval()
                        || !t.idle_compaction_due(now)
                    {
                        return None;
                    }
                    let last_turn_at = t.last_turn_at()?;
                    if s.idle_compacted_turn.get(&t.id).copied() == Some(last_turn_at) {
                        return None;
                    }
                    Some((t.id, last_turn_at))
                })
                .collect()
        };
        let mut compacted = Vec::with_capacity(targets.len());
        for (id, last_turn_at) in targets {
            self.sm().idle_compacted_turn.insert(id, last_turn_at);
            self.enqueue(id, UserMessage::from("/compact"), cx);
            compacted.push(id);
        }
        compacted
    }

    /// Open the thread's agl session and subscribe to it; returns `(session_id, opening_briefing)`.
    fn open_session(&mut self, id: u64, fresh: Option<String>, cx: &mut Cx<Self>) -> Task<Result<(String, String), String>> {
        let s = self.s();
        let Some(thread) = s.thread(id) else {
            return Task::ready(Err("thread is gone".into()));
        };
        if thread.bot.is_some() && thread.agent.is_empty() {
            return Task::ready(Err(crate::i18n::t("Agents unavailable").into()));
        }
        let project_machine = thread.machine.clone();
        let agent_machine = thread.effective_agent_machine();
        let split_exec = project_machine.is_none() && agent_machine.is_some();
        let agent = thread.agent.clone();
        let name = thread.session_name(fresh.as_deref());
        let previous = fresh.as_ref().and_then(|_| s.sessions.get(&id)).map(|s| (s.id.clone(), s.machine.clone()));
        let native_key = thread.native_session_key();
        // Another device's thread with no project works in a folder of its own
        // there, as one here does; a device too old to make one uses its home.
        let remote_dir = project_machine.clone().filter(|_| thread.project.is_none()).map(|machine| {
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
            resume: if fresh.is_some() { None } else { thread.native_ids.get(&native_key).cloned() },
            // Only local (non-split) sessions attach this machine's local MCP args.
            extra_args: if project_machine.is_none() && !split_exec {
                let from_agent = thread
                    .bot
                    .as_deref()
                    .and_then(|bot_id| s.store.bot(bot_id).map(|b| b.name.clone()))
                    .unwrap_or_else(|| thread.agent.clone());
                let mut args = agl_bridge::agent_protocol(&thread.agent)
                    .and_then(|protocol| crate::mcp_launch::session_extra_args(protocol, id, &thread.access, Some(&from_agent)))
                    .unwrap_or_default();
                if let Some(user_args) = s.store.agent_args.get(&thread.agent) {
                    args.extend(user_args.iter().cloned());
                }
                args
            } else {
                Vec::new()
            },
            ephemeral: false,
        };
        let worktree = thread.worktree.clone();
        let branch = thread.start_branch.clone();
        let project = thread.project.clone();
        let own_dir = thread.own_dir();
        drop(s);
        cx.spawn(async move |this, cx| {
            if let Some(project) = project.filter(|_| worktree.is_some() || branch.is_some()) {
                if let Some(machine) = project_machine.as_deref() {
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
                let (exists, shared) = this.update(cx, |this, cx| {
                    let mut state = this.sm();
                    let Some(thread) = state.thread_mut(id) else {
                        let shared = worktree.as_ref().is_some_and(|w| state.store.threads.iter()
                            .any(|t| t.worktree.as_ref().is_some_and(|other| other.same(w))));
                        return (false, shared);
                    };
                    if project_machine.is_some()
                        && let Some(worktree) = &mut thread.worktree
                        && worktree.checkout_dir != opts.cwd
                    {
                        worktree.checkout_dir.clone_from(&opts.cwd);
                        state.store.save();
                    }
                    cx.notify();
                    (true, false)
                }).map_err(|_| "the app is closing".to_string())?;
                if !exists {
                    // Deletion can arrive while checkout is still in flight;
                    // a worktree another thread works in stays.
                    if let Some(worktree) = worktree.filter(|_| !shared) {
                        if let Some(machine) = project_machine.as_deref() {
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

            let mut remote_briefing = String::new();
            if split_exec
                && let Some(runner_id) = agent_machine.as_deref()
            {
                let local_root = match opts.cwd.clone() {
                    Some(dir) => dir,
                    None => {
                        let _ = std::fs::create_dir_all(&own_dir);
                        own_dir
                    }
                };
                let grant = crate::remote_workspace::issue_grant(id, &local_root, &opts.access, runner_id)
                    .map_err(|err| format!("{err:#}"))?;
                let instructions: Vec<serde_json::Value> =
                    crate::remote_workspace::read_project_instructions(&local_root)
                        .into_iter()
                        .map(|(name, content)| serde_json::json!({ "name": name, "content": content }))
                        .collect();
                let policy = crate::automation::policy();
                let with_browser = policy.browser_use_enabled || policy.headless_browser_enabled;
                let with_computer = crate::computer_use::supported() && policy.computer_use_enabled;
                let project_machine_name = remote::this_name();
                let prepared = agl_bridge::backend_for(Some(runner_id), crate::sync::SERVICE)
                    .call(
                        "remote_agent.prepare_session",
                        serde_json::json!({
                            "agent": opts.agent,
                            "thread_id": id,
                            "project_dir": local_root.to_string_lossy(),
                            "project_machine_name": project_machine_name,
                            "project_identities": remote::self_identities(),
                            "access": opts.access,
                            "grant": grant,
                            "with_browser": with_browser,
                            "with_computer": with_computer,
                            "instructions": instructions,
                        }),
                    )
                    .await
                    .map_err(|err| {
                        let msg = format!("{err:#}");
                        if msg.contains("unknown method") {
                            tf(
                                "{device} needs to be updated to the latest CodeAny version to run remote agents for this project.",
                                &[("device", remote::name_of(runner_id))],
                            )
                        } else {
                            msg
                        }
                    })?;
                if let Some(shadow_cwd) = prepared["cwd"].as_str() {
                    opts.cwd = Some(std::path::PathBuf::from(shadow_cwd));
                }
                if let Some(extra) = prepared["extra_args"].as_array() {
                    opts.extra_args = extra
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect();
                }
                if let Some(session_access) = prepared["session_access"].as_str() {
                    opts.access = session_access.to_string();
                }
                let has_workspace_mcp = prepared["has_workspace_mcp"].as_bool().unwrap_or(false);
                let hard_isolated = prepared["hard_isolated"].as_bool().unwrap_or(false);
                remote_briefing = crate::remote_workspace::remote_session_briefing(
                    &project_machine_name,
                    &local_root,
                    std::env::consts::OS,
                    has_workspace_mcp,
                    hard_isolated,
                    with_browser,
                    with_computer,
                );
            }

            let backend = agl_bridge::backend(agent_machine.as_deref());
            if let Some((id, previous_machine)) = previous {
                agl_bridge::backend(previous_machine.as_deref()).close_for_reset(&id).await.map_err(|err| format!("{err:#}"))?;
            }
            let meta = backend.open_session(name, opts)
                .await
                .map_err(|err| format!("{err:#}"))?;
            let mut events = backend.subscribe(meta.id.clone()).await.map_err(|err| format!("{err:#}"))?;
            this.update(cx, |this, cx| {
                if this.s().thread(id).is_none() {
                    backend.close(meta.id);
                    crate::remote_workspace::revoke_thread_grants(id);
                    return Err("thread is gone".into());
                }
                if let Some(epoch) = fresh {
                    let mut s = this.sm();
                    let thread = s.thread_mut(id).expect("thread checked above");
                    thread.session_epoch = Some(epoch);
                    thread.native_ids.clear();
                    let seen = thread.items.len();
                    thread.seen.values_mut().for_each(|n| *n = seen);
                    let key = thread.native_session_key();
                    thread.seen.insert(key, seen);
                    thread.context = None;
                    s.store.save();
                }
                let source = meta.id.clone();
                let task = cx.spawn(async move |this, cx| {
                    while let Some(event) = events.next().await {
                        let current = this.update(cx, |this, cx| {
                            if !this.s().sessions.get(&id).is_some_and(|session| session.id == source) { return false; }
                            this.apply_event(id, event, cx);
                            true
                        });
                        if !current.unwrap_or(false) {
                            break;
                        }
                    }
                });
                this.sm().sessions.insert(
                    id,
                    Session { id: meta.id.clone(), agent, machine: agent_machine, features: meta.features, _events: task },
                );
                Ok((meta.id, remote_briefing))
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
        // A message that starts a new session (a scheduled run's, so set):
        // the agent leaves the thread so far behind, which stays shown.
        let Some(pending) = s.pending_prompts.get(&id).and_then(VecDeque::front) else { return };
        if !matches!(pending.state, PromptState::Waiting) {
            return;
        }
        let fresh = !running && pending.message.fresh;
        if fresh && s.has_running_task(id) {
            return;
        }
        // Cloud-backed bots (FastClaw / Grok Bot) run turns directly against their remote API.
        let cloud_bot = s
            .thread(id)
            .filter(|t| t.machine.is_none())
            .and_then(|t| t.bot.as_deref())
            .and_then(|bid| s.store.bot(bid))
            .filter(|b| b.device.is_none() && (b.is_fastclaw() || b.is_grok_bot()))
            .cloned();
        if let Some(bot) = cloud_bot {
            if running {
                return;
            }
            drop(s);
            if bot.is_fastclaw() {
                self.dispatch_fastclaw_prompt(id, bot, cx);
            } else {
                self.dispatch_grok_bot_prompt(id, bot, cx);
            }
            return;
        }
        let changed_settings = !running && s.sync_private_topic(id);
        let context = match s.thread(id) {
            Some(thread) if !fresh && !running => thread.handoff_context().unwrap_or_default(),
            Some(_) => String::new(),
            None => return,
        };
        let project_machine = s.thread(id).and_then(|t| t.machine.clone());
        let agent_machine = s.thread(id).and_then(Thread::effective_agent_machine);
        let split_exec = project_machine.is_none() && agent_machine.is_some();
        let session = s.live_agl_session(id).filter(|_| !fresh).map(|s| s.id.clone());
        // Reopen the same named session and await its configuration before
        // sending. A failed reopen must take that path again on retry.
        if changed_settings && !fresh {
            s.sessions.remove(&id);
        }
        // A new session here learns about the other devices and built-in
        // scheduled tasks (for local non-split sessions; split sessions get a
        // remote-workspace briefing from `open_session` instead).
        let briefing = if project_machine.is_none() && !split_exec && session.is_none() && !running {
            // The command reaches CodeAny on a device, which a server has not.
            let names: Vec<String> = s.hosts.iter().filter(|h| !h.ssh).map(|h| h.name.clone()).collect();
            let devices = crate::device_cli::briefing(id, &names).unwrap_or_default();
            let agent_id = s.thread(id).map(|t| t.agent.clone()).unwrap_or_default();
            let protocol = agl_bridge::agent_protocol(&agent_id);
            let has_mcp = protocol.is_some_and(crate::mcp_launch::supports_auto_inject);
            let is_claude = protocol == Some(agl::agents::Protocol::Claude);
            let is_codex = protocol == Some(agl::agents::Protocol::Codex);
            crate::mcp_launch::sync_automation_mcp_configs();
            let has_automation_mcp = crate::mcp_launch::agent_has_automation_mcp(&agent_id, protocol);
            let tasks = crate::briefing::tasks(id, has_mcp).unwrap_or_default();
            let from_name = s
                .thread(id)
                .and_then(|t| {
                    t.bot
                        .as_deref()
                        .and_then(|bid| s.store.bot(bid).map(|b| b.name.clone()))
                        .or_else(|| Some(t.agent.clone()))
                })
                .unwrap_or_else(|| "agent".to_string());
            let peers = crate::briefing::peers(id, &from_name, has_mcp).unwrap_or_default();
            let connectors = crate::briefing::connectors(has_mcp).unwrap_or_default();
            let automation = crate::briefing::automation(id, has_automation_mcp, is_claude, is_codex).unwrap_or_default();
            let skills = crate::briefing::skills(has_mcp || has_automation_mcp);
            // Only inject Generative UI card instructions for interactive desktop
            // 1:1 threads — never for headless server mode, IM-bridged bot/group
            // chats, peer `codeany ask` calls, or scheduled tasks.
            let supports_ui_cards = !crate::is_server_mode()
                && s.thread(id).is_some_and(|t| {
                    t.bot.is_none()
                        && t.member_of.is_none()
                        && t.group.is_none()
                        && t.task.is_none()
                });
            let ui_cards = if supports_ui_cards {
                crate::briefing::ui_cards()
            } else {
                String::new()
            };
            devices + &tasks + &peers + &connectors + &automation + &skills + &ui_cards
        } else if split_exec && session.is_none() && !running {
            let supports_ui_cards = !crate::is_server_mode()
                && s.thread(id).is_some_and(|t| {
                    t.bot.is_none()
                        && t.member_of.is_none()
                        && t.group.is_none()
                        && t.task.is_none()
                });
            if supports_ui_cards {
                crate::briefing::ui_cards()
            } else {
                String::new()
            }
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
        let pending = s.pending_prompts.get_mut(&id).and_then(VecDeque::front_mut).expect("waiting prompt checked above");
        let turn_id = pending.turn_id.clone();
        let mut message = pending.message.clone();
        let prefix = briefing + &persona + &context;
        pending.state = PromptState::Sending;
        drop(s);
        let open = session
            .filter(|_| !changed_settings)
            .map_or_else(
                || self.open_session(id, fresh.then(|| turn_id.clone()), cx),
                |session| Task::ready(Ok((session, String::new()))),
            );
        let mode = if running { "steer" } else { "queue" };
        cx.spawn(async move |this, cx| {
            // In Split Execution, attachments stay on `project_machine` (`None`)
            // and are whitelisted read-only for the remote `Read` tool; otherwise
            // ensure every attachment lives on the device where the agent runs.
            let attach_target = if split_exec { None } else { agent_machine.as_deref() };
            let uploaded = if !message.images.is_empty()
                && (attach_target.is_some() || !message.attachment_machines.is_empty())
            {
                resolve_attachments_for_target(
                    attach_target,
                    &message.images,
                    &message.attachment_machines,
                )
                .await
                .map(|paths| {
                    message.images = paths;
                    message.attachment_machines.clear();
                })
            } else {
                Ok(())
            };
            let result = match (uploaded, open.await) {
                (Err(err), _) | (_, Err(err)) => Err(err),
                (Ok(()), Ok((session_id, remote_briefing))) => {
                    if split_exec && !message.images.is_empty() {
                        crate::remote_workspace::allow_grant_files(id, &message.images);
                    }
                    agl_bridge::backend(agent_machine.as_deref())
                        .prompt(&session_id, &turn_id, remote_briefing + &prefix + &message.prompt(), mode)
                        .await
                        .map_err(|err| format!("{err:#}"))
                }
            };
            if let Err(err) = result {
                this.update(cx, |this, cx| {
                    if let Some(pending) = this.sm().pending_prompt_mut(id, &turn_id)
                        && matches!(pending.state, PromptState::Sending)
                    {
                        pending.state = PromptState::Failed(err.clone());
                    }
                    this.finish_task_run(&turn_id, Some(err.clone()), cx);
                    this.member_failed(id, &turn_id, err, cx);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
        cx.notify();
    }

    /// Run a queued prompt on a FastClaw cloud agent bot directly via
    /// FastClaw's `/v1/chat/completions` SSE endpoint.
    fn dispatch_fastclaw_prompt(&mut self, id: u64, bot: Bot, cx: &mut Cx<Self>) {
        let Some(agent_id) = bot.cloud_agent_id().map(str::to_string) else {
            return;
        };
        let (turn_id, message, session_key) = {
            let mut s = self.sm();
            let Some(chat_id) = s.thread(id).map(|t| t.member_of.unwrap_or(t.id)) else {
                return;
            };
            let Some(pending) = s.pending_prompts.get_mut(&id).and_then(VecDeque::front_mut) else {
                return;
            };
            if !matches!(pending.state, PromptState::Waiting) {
                return;
            }
            let turn_id = pending.turn_id.clone();
            let message = pending.message.clone();
            pending.state = PromptState::Sending;
            let session_key = crate::fastclaw::session_key(chat_id, id);
            (turn_id, message, session_key)
        };

        let cancel = tokio_util::sync::CancellationToken::new();
        self.sm().cloud_cancels.insert(id, cancel.clone());
        let started_at = std::time::Instant::now();

        self.apply_event(id, AgentEvent::Status { status: "running".into() }, cx);
        self.apply_event(id, AgentEvent::TurnStarted { turn_id: turn_id.clone() }, cx);

        cx.spawn(async move |this, cx| {
            let mut message = message;
            let attachments_ok = if !message.images.is_empty() && !message.attachment_machines.is_empty() {
                resolve_attachments_for_target(None, &message.images, &message.attachment_machines)
                    .await
                    .map(|paths| {
                        message.images = paths;
                        message.attachment_machines.clear();
                    })
            } else {
                Ok(())
            };

            let prompt_text = if message.text.trim().is_empty() && !message.images.is_empty() {
                "Please look at the attached image(s).".to_string()
            } else {
                message.text.clone()
            };

            let (tx, mut rx) = futures::channel::mpsc::unbounded::<crate::fastclaw::StreamEvent>();
            let cancel_for_req = cancel.clone();
            let images = message.images.clone();
            let handle = agl_bridge::runtime().spawn(async move {
                if let Err(err) = attachments_ok {
                    return Err(anyhow::anyhow!(err));
                }
                let client = crate::fastclaw::active_client()?;
                let mut streamed_text = String::new();
                let outcome = client
                    .stream_chat(
                        &agent_id,
                        &session_key,
                        &prompt_text,
                        &images,
                        cancel_for_req,
                        |ev| {
                            if let crate::fastclaw::StreamEvent::TextDelta(ref delta) = ev {
                                streamed_text.push_str(delta);
                            }
                            let _ = tx.unbounded_send(ev);
                        },
                    )
                    .await?;
                let downloaded = download_fastclaw_assets(&client, id, &outcome.files, &streamed_text).await;
                Ok::<_, anyhow::Error>(downloaded)
            });

            while let Some(ev) = rx.next().await {
                let agent_event = match ev {
                    crate::fastclaw::StreamEvent::TextDelta(text) => {
                        Some(AgentEvent::TextDelta { text, phase: None })
                    }
                    crate::fastclaw::StreamEvent::Reasoning(text) => {
                        Some(AgentEvent::Reasoning { text })
                    }
                    crate::fastclaw::StreamEvent::ToolStart { id: call_id, name } => {
                        Some(AgentEvent::ToolStart {
                            call_id,
                            name,
                            input: serde_json::json!({}),
                        })
                    }
                    crate::fastclaw::StreamEvent::ToolEnd { id: call_id, ok } => {
                        Some(AgentEvent::ToolEnd {
                            call_id,
                            ok,
                            output: String::new(),
                            images: Vec::new(),
                        })
                    }
                    crate::fastclaw::StreamEvent::Files(_) => None,
                };
                if let Some(agent_event) = agent_event {
                    let ok = this.update(cx, |this, cx| {
                        this.apply_event(id, agent_event, cx);
                    });
                    if ok.is_err() {
                        cancel.cancel();
                        return;
                    }
                }
            }

            let finished = handle.await;
            let elapsed_ms = started_at.elapsed().as_millis() as u64;
            let was_cancelled = cancel.is_cancelled();

            let _ = this.update(cx, |this, cx| {
                this.sm().cloud_cancels.remove(&id);
                let (outcome, error) = match finished {
                    Ok(Ok(downloaded)) => {
                        if !downloaded.is_empty() {
                            let mut s = this.sm();
                            if let Some(thread) = s.thread_mut(id) {
                                apply_fastclaw_downloaded_assets(&mut thread.items, downloaded);
                            }
                        }
                        ("completed".to_string(), None)
                    }
                    Ok(Err(_)) if was_cancelled => ("aborted".to_string(), None),
                    Ok(Err(err)) => ("failed".to_string(), Some(format!("{err:#}"))),
                    Err(err) if was_cancelled => {
                        let _ = err;
                        ("aborted".to_string(), None)
                    }
                    Err(err) => ("failed".to_string(), Some(format!("FastClaw task error: {err}"))),
                };

                this.apply_event(
                    id,
                    AgentEvent::TurnEnded {
                        turn_id,
                        outcome,
                        error,
                        error_code: None,
                        usage: None,
                        timing: Some(serde_json::json!({ "total_ms": elapsed_ms })),
                        text: None,
                    },
                    cx,
                );
                this.apply_event(id, AgentEvent::Status { status: "idle".into() }, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Run a queued prompt on a Grok Bot (Webhook Bot) via the `codeany.ai`
    /// callback relay and the bot's configured webhook URL.
    fn dispatch_grok_bot_prompt(&mut self, id: u64, bot: Bot, cx: &mut Cx<Self>) {
        let Some(entry_id) = bot.cloud_agent_id().map(str::to_string) else {
            return;
        };
        let (turn_id, message, session_id, history) = {
            let mut s = self.sm();
            let Some(chat_id) = s.thread(id).map(|t| t.member_of.unwrap_or(t.id)) else {
                return;
            };
            // Gather up to 10 recent messages from the parent chat for context
            // (excluding the very last user message which is sent as `message`).
            let history: Vec<crate::grok_bot::HistoryItem> = s
                .thread(chat_id)
                .and_then(|t| t.group.as_ref())
                .map(|g| {
                    let msgs = &g.messages;
                    let end = msgs.len().saturating_sub(1);
                    let start = end.saturating_sub(10);
                    msgs[start..end]
                        .iter()
                        .filter(|m| {
                            !m.error
                                && !m.text.trim().is_empty()
                                && !crate::grok_bot::is_forwarded_no_reply_message(&m.text)
                        })
                        .map(|m| crate::grok_bot::HistoryItem {
                            role: if m.from.is_some() {
                                "assistant".to_string()
                            } else {
                                "user".to_string()
                            },
                            content: m.text.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let Some(pending) = s.pending_prompts.get_mut(&id).and_then(VecDeque::front_mut) else {
                return;
            };
            if !matches!(pending.state, PromptState::Waiting) {
                return;
            }
            let turn_id = pending.turn_id.clone();
            let message = pending.message.clone();
            pending.state = PromptState::Sending;
            let session_id = format!("codeany:{chat_id}:{id}");
            (turn_id, message, session_id, history)
        };

        let cancel = tokio_util::sync::CancellationToken::new();
        {
            let mut s = self.sm();
            s.cloud_cancels.insert(id, cancel.clone());
            s.notes.insert(id, crate::i18n::t("Waiting for Grok Bot reply…").to_string());
        }
        let started_at = std::time::Instant::now();

        self.apply_event(id, AgentEvent::Status { status: "running".into() }, cx);
        self.apply_event(id, AgentEvent::TurnStarted { turn_id: turn_id.clone() }, cx);

        cx.spawn(async move |this, cx| {
            let prompt_text = message.text.clone();
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<String>();
            let cancel_for_req = cancel.clone();

            let handle = agl_bridge::runtime().spawn(async move {
                let (entry, secret, cloud) = crate::grok_bot::resolve_turn_runtime(&entry_id)?;
                let relay = crate::grok_bot::RelayClient::from_cloud_auth(&cloud)?;
                relay
                    .run_turn(
                        &entry,
                        &secret,
                        &session_id,
                        &prompt_text,
                        &history,
                        cancel_for_req,
                        |progress| {
                            let _ = tx.unbounded_send(progress);
                        },
                    )
                    .await
            });

            while let Some(progress) = rx.next().await {
                let ok = this.update(cx, |this, cx| {
                    this.sm().notes.insert(id, progress);
                    cx.emit(HubEvent::ThreadChanged(id));
                    cx.notify();
                });
                if ok.is_err() {
                    cancel.cancel();
                    return;
                }
            }

            let finished = handle.await;
            let elapsed_ms = started_at.elapsed().as_millis() as u64;
            let was_cancelled = cancel.is_cancelled();

            let _ = this.update(cx, |this, cx| {
                this.sm().cloud_cancels.remove(&id);
                let (outcome, error) = match finished {
                    Ok(Ok(crate::grok_bot::TurnOutcome::Replied(reply))) => {
                        if !reply.is_empty() {
                            this.apply_event(
                                id,
                                AgentEvent::TextDelta {
                                    text: reply,
                                    phase: None,
                                },
                                cx,
                            );
                        }
                        ("completed".to_string(), None)
                    }
                    Ok(Ok(crate::grok_bot::TurnOutcome::ForwardedNoReply)) => {
                        this.apply_event(
                            id,
                            AgentEvent::TextDelta {
                                text: crate::i18n::t(crate::grok_bot::FORWARDED_NO_REPLY_MESSAGE)
                                    .to_string(),
                                phase: None,
                            },
                            cx,
                        );
                        ("completed".to_string(), None)
                    }
                    Ok(Err(_)) if was_cancelled => ("aborted".to_string(), None),
                    Ok(Err(err)) => ("failed".to_string(), Some(format!("{err:#}"))),
                    Err(_) if was_cancelled => ("aborted".to_string(), None),
                    Err(err) => ("failed".to_string(), Some(format!("Grok Bot task error: {err}"))),
                };

                this.apply_event(
                    id,
                    AgentEvent::TurnEnded {
                        turn_id,
                        outcome,
                        error,
                        error_code: None,
                        usage: None,
                        timing: Some(serde_json::json!({ "total_ms": elapsed_ms })),
                        text: None,
                    },
                    cx,
                );
                this.apply_event(id, AgentEvent::Status { status: "idle".into() }, cx);
            });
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
                match resolve_attachments_for_target(
                    Some(&machine),
                    &message.images,
                    &message.attachment_machines,
                )
                .await
                {
                    Ok(paths) => {
                        message.images = paths;
                        message.attachment_machines.clear();
                    }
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

    /// Another device asks to act on a thread or bot that runs here.
    fn command(&mut self, method: &str, params: serde_json::Value, cx: &mut Cx<Self>) -> Result<serde_json::Value, String> {
        if method == "workspace.monitor_ready" {
            let (id, notice) = crate::remote_workspace::monitor_notice(&params).map_err(|e| e.to_string())?;
            let state = self.s();
            if !state.thread(id).is_some_and(|t| t.machine.is_none() && !t.settled) {
                return Err("monitor thread is no longer active".into());
            }
            // Avoid accumulating turns from a noisy command while an agent or user prompt is busy.
            if state.running.contains(&id) || state.pending_prompts.get(&id).is_some_and(|q| !q.is_empty()) {
                return Ok(serde_json::json!(false));
            }
            drop(state);
            self.enqueue(id, UserMessage::from(notice), cx);
            return Ok(serde_json::json!(true));
        }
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
            if let crate::ssh::migration::Record::Thread(t) = &record {
                let s = self.s();
                if t.is_bot_space() || s.thread(t.id).is_some_and(Thread::is_bot_space) {
                    return Err("bot chats belong to this device".into());
                }
                if s.is_busy(t.id) || s.has_running_task(t.id) {
                    return Err("a turn is still running in the destination thread".into());
                }
            }
            record.apply(source, &mut self.sm().store).map_err(|err| format!("{err:#}"))?;
            self.announce(HubEvent::WorkspacesChanged, cx);
            return Ok(serde_json::json!(true));
        }
        if method == "bots.create" {
            let profile: crate::desktop_core::BotProfile =
                serde_json::from_value(params["profile"].clone()).map_err(|e| e.to_string())?;
            let preferred_agent: Option<String> =
                serde_json::from_value(params["preferred_agent"].clone()).unwrap_or(None);
            let access = params["access"].as_str().unwrap_or("edit").to_string();
            let requested_workspace: Option<String> =
                serde_json::from_value(params["workspace"].clone()).unwrap_or(None);
            let (agent, model, effort, need_detect, workspace) = {
                let s = self.s();
                let workspace = requested_workspace.filter(|id| {
                    s.store.workspaces.iter().any(|w| w.device.is_none() && &w.id == id)
                });
                let cached = s.agents_cache.get(&None);
                let (agent, model, effort) = match profile.agent.filter(|a| !a.is_empty()) {
                    Some(agent) => (agent, profile.model.filter(|m| m != "default"), profile.effort),
                    None => {
                        let detected = cached.and_then(|result| result.as_deref().ok()).unwrap_or_default();
                        let agent = bots::available_agent(detected, &s.store.enabled_agents, preferred_agent.as_deref())
                            .map(|agent| agent.id.clone())
                            .unwrap_or_default();
                        (agent, None, None)
                    }
                };
                (agent, model, effort, cached.is_none(), workspace)
            };
            let avatar = if profile.avatar.trim().is_empty() {
                let (shape, color) = crate::bot_avatars::pick_default(self.s().store.bots.len());
                crate::bot_avatars::encode(shape.id, color.id)
            } else {
                profile.avatar
            };
            let bot = Bot {
                description: profile.description,
                instructions: profile.instructions.unwrap_or_default(),
                model,
                effort,
                workspace,
                ..Bot::new(profile.name, avatar, agent, access)
            };
            if self.s().store.bot(&bot.id).is_some() {
                return Err("bot ID is already in use".into());
            }
            let created = bot.clone();
            self.save_bot(bot, cx);
            if need_detect && created.agent.is_empty() {
                self.detect_agents(None, cx);
            }
            return Ok(serde_json::json!({ "bot": created }));
        }
        if method == "bots.edit_profile" {
            let id = params["id"].as_str().ok_or("id is required")?;
            crate::desktop_core::check_profile_id(id).map_err(|e| format!("{e:#}"))?;
            let profile: crate::desktop_core::BotProfile =
                serde_json::from_value(params["profile"].clone()).map_err(|e| e.to_string())?;
            let mut bot = self
                .s()
                .store
                .bot(id)
                .filter(|b| b.device.is_none())
                .cloned()
                .ok_or("bot is gone")?;
            if bot.is_cloud() {
                return Err(if bot.is_grok_bot() {
                    "Grok Bots are managed in Settings → Integrations and cannot be edited here."
                } else {
                    "Cloud agents are managed on FastClaw and cannot be edited locally."
                }
                .into());
            }
            bot.name = profile.name;
            if !profile.avatar.trim().is_empty() {
                bot.avatar = profile.avatar;
            }
            bot.description = profile.description;
            if let Some(instructions) = profile.instructions {
                bot.instructions = instructions;
            }
            let set_model = if let Some(agent) = profile.agent.filter(|a| !a.is_empty()) {
                bot.agent = agent;
                bot.model = profile.model.filter(|m| m != "default");
                bot.effort = profile.effort;
                true
            } else {
                false
            };
            let set_access = if let Some(access) = profile.access.filter(|a| !a.is_empty()) {
                bot.access = access;
                true
            } else {
                false
            };
            let updated = bot.clone();
            self.save_bot(bot, cx);
            if set_model {
                self.sync_bot_chat_model(&updated, cx);
            }
            if set_access {
                self.sync_bot_chat_access(&updated, cx);
            }
            return Ok(serde_json::json!({ "bot": updated }));
        }
        if method == "agents.args_get" {
            let agent = params["agent"].as_str().ok_or("agent is required")?;
            let args = self.s().store.agent_args.get(agent).cloned().unwrap_or_default();
            return Ok(serde_json::json!({ "args": args }));
        }
        if method == "agents.args_set" {
            let agent = params["agent"].as_str().ok_or("agent is required")?;
            let args: Vec<String> = serde_json::from_value(params["args"].clone()).unwrap_or_default();
            {
                let mut s = self.sm();
                if args.is_empty() {
                    s.store.agent_args.remove(agent);
                } else {
                    s.store.agent_args.insert(agent.to_string(), args);
                }
                s.store.save();
            }
            cx.notify();
            return Ok(serde_json::json!({ "ok": true }));
        }
        if method == "bots.import_cloud" {
            let base_url = params["base_url"].as_str().unwrap_or("").to_string();
            let agents: Vec<crate::fastclaw::RemoteAgent> =
                serde_json::from_value(params["agents"].clone()).map_err(|e| e.to_string())?;
            let workspace: Option<String> =
                serde_json::from_value(params["workspace"].clone()).unwrap_or(None);
            let bots = self.import_fastclaw_agents(&base_url, &agents, workspace, cx);
            return Ok(serde_json::json!({ "bots": bots }));
        }
        if method == "bots.sync_grok_bot" {
            let entry: crate::grok_bot::PublicBotEntry =
                serde_json::from_value(params["entry"].clone()).map_err(|e| e.to_string())?;
            let workspace: Option<String> =
                serde_json::from_value(params["workspace"].clone()).unwrap_or(None);
            let bot = self.sync_grok_bot(&entry, workspace, cx);
            return Ok(serde_json::json!({ "bot": bot }));
        }
        if method == "bots.delete_grok_bot" {
            let entry_id = params["entry_id"].as_str().ok_or("entry_id is required")?;
            let deleted_id = self.delete_grok_bot_by_entry(entry_id, cx);
            return Ok(serde_json::json!({ "deleted_id": deleted_id }));
        }
        if method == "bots.delete" {
            let id = params["id"].as_str().ok_or("id is required")?;
            crate::desktop_core::check_profile_id(id).map_err(|e| format!("{e:#}"))?;
            if !self.s().store.bot(id).is_some_and(|b| b.device.is_none()) {
                return Err("bot is gone".into());
            }
            self.delete_bot(id, cx);
            return Ok(serde_json::json!({ "ok": true }));
        }
        if method == "bots.chat" {
            let id = params["id"].as_str().ok_or("id is required")?;
            crate::desktop_core::check_profile_id(id).map_err(|e| format!("{e:#}"))?;
            if !self.s().store.bot(id).is_some_and(|b| b.device.is_none()) {
                return Err("bot is gone".into());
            }
            let chat_id = self.bot_chat(id, cx).ok_or("bot is gone")?;
            let thread = self.s().thread(chat_id).map(Thread::meta_clone).ok_or("chat is gone")?;
            return Ok(serde_json::json!({ "id": chat_id, "thread": thread }));
        }
        if method == "bots.send" {
            let id = params["id"].as_u64().ok_or("id is required")?;
            let message: UserMessage =
                serde_json::from_value(params["message"].clone()).map_err(|e| e.to_string())?;
            if !self.s().thread(id).is_some_and(|t| t.machine.is_none() && t.group.is_some()) {
                return Err("this chat is no longer available on this device".into());
            }
            let turns = self.send_to_group(id, message, cx);
            let thread = self.s().thread(id).map(Thread::meta_clone);
            return Ok(serde_json::json!({ "turns": turns, "thread": thread }));
        }
        if method == "bots.stop" {
            let id = params["id"].as_u64().ok_or("id is required")?;
            if !self.s().thread(id).is_some_and(|t| t.machine.is_none() && t.group.is_some()) {
                return Err("this chat is no longer available on this device".into());
            }
            self.stop_group(id, cx);
            return Ok(serde_json::json!({ "ok": true }));
        }
        if method == "bots.peer_message" {
            let bot_id = params["bot_id"].as_str().ok_or("bot_id is required")?;
            crate::desktop_core::check_profile_id(bot_id).map_err(|e| format!("{e:#}"))?;
            let from_name = params["from_name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Teammate")
                .to_string();
            let query = params["query"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("query is required")?
                .to_string();
            let context = params["context"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let target_bot = self
                .s()
                .store
                .bot(bot_id)
                .filter(|b| b.device.is_none())
                .cloned()
                .ok_or("target bot is gone")?;
            let peer_sender = {
                let s = self.s();
                let matched = params["from_bot_id"]
                    .as_str()
                    .and_then(|id| s.store.bot(id))
                    .or_else(|| s.store.bots.iter().find(|b| b.name.eq_ignore_ascii_case(&from_name)));
                bots::PeerSender {
                    name: matched.map(|b| b.name.clone()).unwrap_or(from_name),
                    bot_id: matched.map(|b| b.id.clone()),
                    avatar: matched.map(|b| b.avatar.clone()),
                }
            };
            let chat_id = self.bot_chat(bot_id, cx).ok_or("target bot chat could not be opened")?;
            let full_text = match context {
                Some(ctx) => format!("{query}\n\nContext: {ctx}"),
                None => query,
            };
            {
                let mut s = self.sm();
                let thread = s.thread_mut(chat_id).ok_or("target chat is gone")?;
                thread
                    .group
                    .as_mut()
                    .ok_or("target chat has no group state")?
                    .messages
                    .push(bots::GroupMessage::from_peer(peer_sender, full_text));
                thread.updated_at = crate::threads::now_secs();
                if !s.is_shown(chat_id) {
                    s.unread.insert(chat_id);
                }
            }
            let turn_id = self
                .wake_member(chat_id, bot_id, true, false, cx)
                .ok_or("failed to wake target bot")?;
            let member_thread_id = self
                .s()
                .thread(chat_id)
                .and_then(|t| t.group.as_ref()?.topics.last().map(|topic| topic.thread))
                .ok_or("target bot topic thread missing")?;
            self.s().store.save();
            cx.emit(HubEvent::ThreadChanged(chat_id));
            cx.notify();
            return Ok(serde_json::json!({
                "chat_id": chat_id,
                "member_thread_id": member_thread_id,
                "turn_id": turn_id,
                "to_bot_id": target_bot.id,
                "to_name": target_bot.name,
                "to_avatar": target_bot.avatar,
            }));
        }
        if method == "bots.record_peer_exchange" {
            let source_thread = params["source_thread"]
                .as_u64()
                .ok_or("source_thread is required")?;
            let exchange: bots::PeerExchange =
                serde_json::from_value(params["exchange"].clone()).map_err(|e| e.to_string())?;
            let changed_chat = {
                let mut s = self.sm();
                let parent_chat = s.thread(source_thread).and_then(|t| t.member_of);
                let list = s.active_peer_exchanges.entry(source_thread).or_default();
                if let Some(existing) = list.iter_mut().find(|e| e.id == exchange.id) {
                    *existing = exchange.clone();
                } else {
                    list.push(exchange.clone());
                }
                // Also patch an already-persisted message if the parent turn already closed.
                if let Some(chat_id) = parent_chat
                    && let Some(group) = s.thread_mut(chat_id).and_then(|t| t.group.as_mut())
                {
                    for msg in group.messages.iter_mut().rev() {
                        if let Some(existing) = msg.direct_messages.iter_mut().find(|e| e.id == exchange.id) {
                            *existing = exchange.clone();
                            s.store.save();
                            break;
                        }
                    }
                }
                parent_chat.unwrap_or(source_thread)
            };
            cx.emit(HubEvent::ThreadChanged(changed_chat));
            cx.notify();
            return Ok(serde_json::json!({ "ok": true }));
        }
        if method == "groups.save" {
            let mut group: bots::Group =
                serde_json::from_value(params["group"].clone()).map_err(|e| e.to_string())?;
            crate::desktop_core::check_profile_id(&group.id).map_err(|e| format!("{e:#}"))?;
            group.device = None;
            let requested_workspace: Option<String> =
                serde_json::from_value(params["workspace"].clone()).unwrap_or(None);
            let workspace = {
                let s = self.s();
                if !group.bots.iter().all(|id| s.store.bot(id).is_some_and(|b| b.device.is_none())) {
                    return Err("a bot in this group was removed".into());
                }
                requested_workspace.filter(|id| {
                    s.store.workspaces.iter().any(|w| w.device.is_none() && &w.id == id)
                })
            };
            let saved_group = group.clone();
            let chat_id = self.save_group(group, workspace, cx);
            let thread = self.s().thread(chat_id).map(Thread::meta_clone);
            return Ok(serde_json::json!({ "id": chat_id, "group": saved_group, "thread": thread }));
        }
        if method == "groups.current" {
            let tid = params["thread"].as_u64().ok_or("thread is required")?;
            let s = self.s();
            let chat_id = s
                .thread(tid)
                .and_then(|t| t.member_of.or(Some(t.id)))
                .ok_or("thread not found")?;
            let group = s
                .thread(chat_id)
                .filter(|t| t.is_group_chat())
                .and_then(|t| s.store.group_of(t))
                .cloned();
            return Ok(serde_json::json!({ "chat_id": chat_id, "group": group }));
        }
        if method.starts_with("tasks.") {
            return self.task_command(method, params, cx);
        }
        let id = params["id"].as_u64().or_else(|| params["thread"]["id"].as_u64()).ok_or("id is required")?;
        if params["thread"]["id"].as_u64().is_some_and(|sent| sent != id) {
            return Err("thread ID mismatch".into());
        }
        let ours = |this: &Self| this.s().thread(id).is_some_and(|t| t.machine.is_none());
        let ok = serde_json::json!({ "ok": true });
        if method == "threads.prompt" {
            let message: UserMessage = serde_json::from_value(params["message"].clone()).map_err(|e| e.to_string())?;
            let turn_id = params["turn_id"].as_str().map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            if self.s().thread(id).is_none() {
                let mut thread: Thread = serde_json::from_value(params["thread"].clone()).map_err(|e| e.to_string())?;
                if thread.is_bot_space() {
                    return Err("invalid remote thread".into());
                }
                thread.machine = None;
                thread.machine_name = None;
                if thread.agent_machine.as_deref().is_some_and(remote::is_self_id) {
                    thread.agent_machine = None;
                    thread.agent_machine_name = None;
                }
                thread.items.clear();
                thread.native_ids.clear();
                thread.session_epoch = None;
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
            } else if !self.s().thread(id).is_some_and(|t| t.machine.is_none() && !t.is_bot_space()) {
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
            "threads.answer_question" => {
                let answers = if params.get("answers").is_none_or(serde_json::Value::is_null) {
                    None
                } else {
                    Some(
                        serde_json::from_value::<HashMap<String, Vec<String>>>(params["answers"].clone())
                            .map_err(|e| format!("invalid answers: {e}"))?,
                    )
                };
                self.answer_question(id, text("request_id")?, answers, cx);
            }
            "threads.patch" => self.patch(id, &params, cx)?,
            other => return Err(format!("unknown method '{other}'")),
        }
        Ok(ok)
    }

    /// What another device changed on thread `id`, which runs here.
    pub(crate) fn patch(&mut self, id: u64, params: &serde_json::Value, cx: &mut Cx<Self>) -> Result<(), String> {
        let mut s = self.sm();
        let existing_patch = s.thread(id).map(live::Patch::of).ok_or_else(|| "thread is gone".to_string())?;
        let patch: live::Patch = match serde_json::from_value::<live::Patch>(params.clone()) {
            Ok(full) => full,
            Err(_) => {
                // Allow partial patches (e.g. CLI/MCP `configure_thread`) by
                // merging only the keys supplied in `params`.
                let mut merged = serde_json::to_value(&existing_patch).map_err(|e| e.to_string())?;
                if let (Some(dst), Some(src)) = (merged.as_object_mut(), params.as_object()) {
                    for key in ["title", "workspace", "agent", "model", "effort", "access", "settled", "agent_machine", "agent_machine_name"] {
                        if let Some(val) = src.get(key) {
                            dst.insert(key.to_string(), val.clone());
                        }
                    }
                }
                serde_json::from_value(merged).map_err(|e| e.to_string())?
            }
        };
        let owner_is_local = s.thread(id).is_some_and(|t| t.machine.is_none());
        let normalized_agent_machine = patch
            .agent_machine
            .clone()
            .filter(|runner_id| !(owner_is_local && remote::is_self_id(runner_id)));
        let normalized_agent_machine_name = normalized_agent_machine
            .as_ref()
            .and_then(|_| patch.agent_machine_name.clone());
        let workspace_here = patch
            .workspace
            .as_ref()
            .is_none_or(|w| s.store.workspaces.iter().any(|ws| &ws.id == w && Some(&ws.device) == s.thread(id).map(|t| &t.machine)));
        let session = s.live_agl_session(id).map(|session| (session.id.clone(), session.machine.clone()));
        let Some(thread) = s.thread_mut(id) else { return Err("thread is gone".into()) };
        let mut configure = (None, None, None);
        let machine_changed = normalized_agent_machine != thread.agent_machine;
        if patch.agent != thread.agent || patch.model != thread.model || machine_changed {
            let from_label = params["from_label"].as_str().map(str::to_string).unwrap_or_else(|| {
                thread.model.clone().unwrap_or_else(|| thread.agent.clone())
            });
            let to_label = params["to_label"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| patch.model.clone().unwrap_or_else(|| patch.agent.clone()));
            if patch.agent == thread.agent && !machine_changed {
                configure.1 = Some(patch.model.clone().unwrap_or_else(|| "default".into()));
            }
            thread.switch_runtime(
                patch.agent.clone(),
                patch.model.clone(),
                normalized_agent_machine.clone(),
                normalized_agent_machine_name,
                from_label,
                to_label,
            );
        }
        if patch.effort != thread.effort {
            thread.effort = patch.effort.clone();
            configure.2 = patch.effort.clone();
        }
        if patch.access != thread.access {
            thread.access = patch.access.clone();
            configure.0 = Some(patch.access.clone());
            crate::remote_workspace::update_grant_access(id, &patch.access);
        }
        thread.title = patch.title;
        let newly_settled = patch.settled && !thread.settled;
        if patch.settled != thread.settled {
            thread.mark_settled(patch.settled, crate::threads::now_secs());
        }
        if workspace_here {
            thread.workspace = patch.workspace;
        }
        if machine_changed {
            if let Some(old_session) = s.sessions.remove(&id) {
                agl_bridge::backend(old_session.machine.as_deref()).close(old_session.id);
            }
            crate::remote_workspace::revoke_thread_grants(id);
        }
        if newly_settled {
            crate::remote_workspace::revoke_thread_grants(id);
            for set in &mut s.store.tabs {
                set.retain_threads(|t| t != id);
            }
            if !s.is_busy(id) && !s.has_running_task(id) {
                if let Some(live_session) = s.sessions.remove(&id) {
                    agl_bridge::backend(live_session.machine.as_deref()).close(live_session.id);
                }
            }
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

    /// Load an unloaded remote thread's transcript on demand, or touch its LRU
    /// entry if already loaded in memory. For a remote bot/group chat, also
    /// loads its unloaded member/topic threads so inline tool work displays.
    pub fn load_remote_thread(&mut self, id: u64, cx: &mut Cx<Self>) {
        let mut s = self.sm();
        let Some(machine) = s.remote_owner(id) else { return };
        s.last_requested_remote = Some(id);
        let mut targets = vec![id];
        if s.thread(id).is_some_and(|t| t.group.is_some()) {
            let members: Vec<u64> = s
                .store
                .threads
                .iter()
                .filter(|t| t.machine.as_deref() == Some(machine.as_str()) && t.member_of == Some(id))
                .map(|t| t.id)
                .collect();
            targets.extend(members);
        }
        let mut to_fetch = Vec::new();
        let mut changed = Vec::new();
        for target in targets {
            if !s.unloaded_remote.contains_key(&target) {
                if let Some(bytes) = s.thread(target).filter(|t| !t.items.is_empty()).map(|t| estimate_items_bytes(&t.items)) {
                    s.touch_remote_lru(target, bytes);
                }
                continue;
            }
            let cleared_err = s.load_errors.remove(&target).is_some();
            let started = s.loading_remote.insert(target);
            to_fetch.push(target);
            if started || cleared_err {
                changed.push(target);
            }
        }
        drop(s);
        for target in to_fetch {
            live::refetch(machine.clone(), target);
        }
        if !changed.is_empty() {
            for target in changed {
                cx.emit(HubEvent::ThreadChanged(target));
            }
            cx.notify();
        }
    }

    fn apply_fetch_failed(&mut self, machine: String, id: u64, error: String, cx: &mut Cx<Self>) {
        let mut s = self.sm();
        if !s.thread(id).is_some_and(|t| t.machine.as_deref() == Some(machine.as_str())) {
            s.loading_remote.remove(&id);
            return;
        }
        s.loading_remote.remove(&id);
        if s.unloaded_remote.contains_key(&id) {
            s.load_errors.insert(id, error);
        }
        drop(s);
        cx.emit(HubEvent::ThreadChanged(id));
        cx.notify();
    }

    /// What `machine` says about one of its threads shown here.
    fn apply_update(&mut self, machine: String, update: live::Update, cx: &mut Cx<Self>) {
        let id = update.id;
        if update.meta.as_ref().is_some_and(|t| t.id != id) { return; }
        if update.deleted {
            let theirs = self.s().thread(id).is_some_and(|t| t.machine.as_deref() == Some(machine.as_str()));
            live::forget(&machine, id);
            if theirs {
                self.remove_thread(id, false, cx);
            }
            return;
        }
        let mut s = self.sm();
        // The same thread through a route to its device that is gone, or
        // superseded by this route: this route takes its place. Never steal a
        // thread whose workspace is currently owned by `old`, so `thread.machine`
        // and `ws.device` never diverge.
        let thread_ws = update
            .meta
            .as_ref()
            .and_then(|t| t.workspace.as_deref())
            .or_else(|| s.thread(id).and_then(|t| t.workspace.as_deref()));
        let stale = s.thread(id).and_then(|t| t.machine.clone()).filter(|old| {
            if *old == machine {
                return false;
            }
            if s.route_owned_by(old, &machine, thread_ws) {
                return true;
            }
            let old_owns_ws = thread_ws.is_some_and(|ws_id| {
                s.store
                    .workspaces
                    .iter()
                    .any(|w| w.id == ws_id && w.device.as_deref() == Some(old.as_str()))
            });
            !old_owns_ws && s.machine_gone(old)
        });
        let mut route_dropped = false;
        if let Some(old) = &stale {
            if let Some(existing) = s.thread_mut(id) {
                existing.machine = Some(machine.clone());
            }
            live::migrate(old, &machine, id);
            route_dropped = s.drop_route(old);
        }
        let name = s.machine_name(&machine, None);
        let parent = s.parent_chat(id).or_else(|| update.meta.as_ref().and_then(|t| t.member_of));
        let old_group_messages = s.thread(id).and_then(|t| t.group.as_ref()).map_or(0, |g| g.messages.len());
        let had_thread = s.thread(id).is_some();
        let shown = s.is_shown(id) || parent.is_some_and(|p| s.is_shown(p));
        let current_tab = s.is_current_tab(id) || parent.is_some_and(|p| s.is_current_tab(p));
        let wants_transcript = shown
            || current_tab
            || s.last_requested_remote == Some(id)
            || parent.is_some_and(|p| s.last_requested_remote == Some(p))
            || s.loading_remote.contains(&id);
        let was_unloaded = s.unloaded_remote.get(&id).cloned();
        let is_full = update.from == 0
            && update.items.len() == update.len
            && (update.len == 0 || crate::sync::content_hash(&update.items) == update.content.max(1));
        let update_len = update.len;
        let update_content = update.content;
        let update_running = update.live.running;

        let mut loaded_bytes: Option<usize> = None;
        let mut mark_unloaded: Option<RemoteTranscript> = None;
        let mut clear_unloaded = false;
        let mut need_fetch = false;
        let mut items_changed = false;

        let grew = match s.thread_mut(id) {
            // Another thread that happens to share the id: leave it.
            Some(existing) if existing.machine.as_deref() != Some(machine.as_str()) => return,
            Some(existing) => {
                if let Some(prev) = was_unloaded {
                    if is_full {
                        existing.items = update.items;
                        if let Some(mut meta) = update.meta {
                            meta.items = std::mem::take(&mut existing.items);
                            meta.machine = Some(machine.clone());
                            meta.machine_name = existing.machine_name.take().or(Some(name));
                            *existing = meta;
                        }
                        clear_unloaded = true;
                        items_changed = true;
                        if !existing.items.is_empty() {
                            loaded_bytes = Some(estimate_items_bytes(&existing.items));
                        }
                        update_len > prev.len
                    } else {
                        if let Some(mut meta) = update.meta {
                            if meta.created_at == 0 {
                                meta.created_at = existing.effective_created_at();
                            }
                            meta.items = Vec::new();
                            meta.machine = Some(machine.clone());
                            meta.machine_name = existing.machine_name.take().or(Some(name));
                            *existing = meta;
                        }
                        if update_len == 0 {
                            clear_unloaded = true;
                        } else {
                            mark_unloaded = Some(RemoteTranscript { len: update_len, content: update_content });
                            need_fetch = wants_transcript;
                        }
                        update_len > prev.len
                    }
                } else {
                    let before = existing.items.len();
                    let prefix_ok = update.from <= existing.items.len();
                    if prefix_ok {
                        existing.items.truncate(update.from);
                        existing.items.extend(update.items);
                    }
                    if let Some(mut meta) = update.meta {
                        if meta.created_at == 0 {
                            meta.created_at = existing.effective_created_at();
                        }
                        meta.items = std::mem::take(&mut existing.items);
                        meta.machine = Some(machine.clone());
                        meta.machine_name = existing.machine_name.take().or(Some(name));
                        *existing = meta;
                    }
                    let intact = prefix_ok
                        && existing.items.len() == update_len
                        && (update_len == 0 || crate::sync::content_hash(&existing.items) == update_content.max(1));
                    items_changed = existing.items.len() != before;
                    if intact {
                        clear_unloaded = true;
                        if !existing.items.is_empty() {
                            loaded_bytes = Some(estimate_items_bytes(&existing.items));
                        }
                    } else if wants_transcript || update_running {
                        need_fetch = true;
                    } else {
                        // A background thread drifted while nobody looked: drop
                        // its stale items and load fresh on demand when opened.
                        existing.items.clear();
                        existing.items.shrink_to_fit();
                        mark_unloaded = Some(RemoteTranscript { len: update_len, content: update_content });
                        items_changed = true;
                    }
                    update_len > before
                }
            }
            None => {
                let Some(mut thread) = update.meta else {
                    drop(s);
                    live::refetch(machine, id);
                    return;
                };
                thread.machine = Some(machine.clone());
                thread.machine_name = Some(name);
                if thread.created_at == 0 {
                    thread.created_at = thread.effective_created_at();
                }
                let grew = if is_full {
                    thread.items = update.items;
                    clear_unloaded = true;
                    items_changed = !thread.items.is_empty();
                    if !thread.items.is_empty() {
                        loaded_bytes = Some(estimate_items_bytes(&thread.items));
                    }
                    !thread.items.is_empty()
                } else {
                    // Keep metadata in memory right away so the sidebar matches
                    // the owner; fetch the transcript on demand when opened.
                    thread.items.clear();
                    mark_unloaded = Some(RemoteTranscript { len: update_len, content: update_content });
                    need_fetch = wants_transcript;
                    false
                };
                s.store.threads.push(thread);
                grew
            }
        };

        if clear_unloaded {
            s.unloaded_remote.remove(&id);
            s.loading_remote.remove(&id);
            s.load_errors.remove(&id);
            if let Some(bytes) = loaded_bytes {
                s.touch_remote_lru(id, bytes);
            } else {
                s.remote_lru.remove(&id);
            }
        } else if let Some(remote) = mark_unloaded {
            s.remote_lru.remove(&id);
            s.unloaded_remote.insert(id, remote);
        }

        if need_fetch {
            s.load_errors.remove(&id);
            s.loading_remote.insert(id);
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
        match live.member_turn {
            Some(turn) => {
                s.member_turns.insert(id, turn);
            }
            None => {
                s.member_turns.remove(&id);
            }
        }
        let finished = was_running && !live.running;
        let messages_grew = had_thread
            && s.thread(id)
                .and_then(|t| t.group.as_ref())
                .is_some_and(|g| g.messages.len() > old_group_messages && g.messages.last().is_some_and(|m| m.from.is_some()));
        if parent.is_none() && (grew || messages_grew || finished) && !shown && !live.running {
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
        let evicted = s.evict_remote_transcripts(REMOTE_CACHE_MAX_THREADS, REMOTE_CACHE_MAX_BYTES);
        // Saved once it settles or grows (or workspaces change), not with every streamed word.
        let ws_before = s.store.workspaces.len();
        s.store.ensure_workspaces(&remote::this_name());
        if items_changed || s.store.workspaces.len() != ws_before {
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
        for evicted_id in evicted {
            cx.emit(HubEvent::ThreadChanged(evicted_id));
        }
        cx.emit(HubEvent::ThreadChanged(id));
        cx.notify();
    }

    /// Every thread `machine` has: those shown here that it lacks are gone,
    /// and any missing or drifted records are reconciled.
    fn apply_listed(&mut self, machine: String, listed: Vec<live::Listed>, cx: &mut Cx<Self>) {
        let ids: HashSet<u64> = listed.iter().map(|l| l.id).collect();
        let gone: Vec<u64> = {
            let s = self.s();
            s.store
                .threads
                .iter()
                .filter(|t| t.machine.as_deref() == Some(machine.as_str()) && !ids.contains(&t.id))
                // One made here whose first message is still on its way.
                .filter(|t| (!t.items.is_empty() || t.group.is_some() || s.unloaded_remote.contains_key(&t.id)) && !s.outbox.contains_key(&t.id))
                .map(|t| t.id)
                .collect()
        };
        for id in gone {
            live::forget(&machine, id);
            self.remove_thread(id, false, cx);
        }
        let mut to_fetch = Vec::new();
        let mut changed = Vec::new();
        {
            let mut s = self.sm();
            for item in &listed {
                let wants = s.is_shown(item.id)
                    || s.is_current_tab(item.id)
                    || s.last_requested_remote == Some(item.id);
                let running = s.running.contains(&item.id);
                match s.thread(item.id).map(|t| (t.machine.as_deref() == Some(machine.as_str()), t.items.len(), crate::sync::content_hash(&t.items))) {
                    None => {
                        // Owner has a thread whose metadata did not arrive yet.
                        to_fetch.push(item.id);
                    }
                    Some((false, _, _)) => {}
                    Some((true, _, _)) if s.unloaded_remote.contains_key(&item.id) => {
                        if item.len == 0 {
                            s.unloaded_remote.remove(&item.id);
                            s.loading_remote.remove(&item.id);
                            s.load_errors.remove(&item.id);
                            changed.push(item.id);
                        } else {
                            s.unloaded_remote.insert(item.id, RemoteTranscript { len: item.len, content: item.content });
                            if wants {
                                s.load_errors.remove(&item.id);
                                s.loading_remote.insert(item.id);
                                to_fetch.push(item.id);
                                changed.push(item.id);
                            }
                        }
                    }
                    Some((true, len, hash)) => {
                        let intact = len == item.len && (item.len == 0 || hash == item.content.max(1));
                        if !intact {
                            if wants || running {
                                s.load_errors.remove(&item.id);
                                s.loading_remote.insert(item.id);
                                to_fetch.push(item.id);
                                changed.push(item.id);
                            } else if let Some(thread) = s.thread_mut(item.id) {
                                thread.items.clear();
                                thread.items.shrink_to_fit();
                                s.remote_lru.remove(&item.id);
                                s.unloaded_remote.insert(item.id, RemoteTranscript { len: item.len, content: item.content });
                                changed.push(item.id);
                            }
                        }
                    }
                }
            }
        }
        for id in to_fetch {
            live::refetch(machine.clone(), id);
        }
        for id in changed {
            cx.emit(HubEvent::ThreadChanged(id));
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
        if let Some(cancel) = self.sm().cloud_cancels.remove(&id) {
            cancel.cancel();
            cx.notify();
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

    pub fn answer_question(
        &mut self,
        id: u64,
        request_id: String,
        answers: Option<HashMap<String, Vec<String>>>,
        cx: &mut Cx<Self>,
    ) {
        let owner = self.s().remote_owner(id);
        if let Some(machine) = owner {
            ask_owner(
                machine,
                "threads.answer_question",
                serde_json::json!({ "id": id, "request_id": request_id, "answers": answers }),
            );
            return;
        }
        if let Some(session) = self.s().sessions.get(&id) {
            agl_bridge::backend(session.machine.as_deref())
                .answer_question(session.id.clone(), request_id, answers);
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
            for bot in self.sm().store.bots.iter_mut().filter(|b| b.device.is_none() && b.workspace.as_ref() == Some(id)) {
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
            s.member_turns.remove(id);
            s.remote_pending.remove(id);
            s.remote_steer.remove(id);
            s.recent_ends.remove(id);
            s.notes.remove(id);
            s.unread.remove(id);
            s.tasks.remove(id);
            s.unloaded_remote.remove(id);
            s.loading_remote.remove(id);
            s.load_errors.remove(id);
            s.remote_lru.remove(id);
            if s.last_requested_remote == Some(*id) {
                s.last_requested_remote = None;
            }
            live::forget(machine, *id);
        }
        // A message still on its way there fails, rather than vanish.
        let waiting: Vec<u64> = ids.iter().copied().filter(|id| s.outbox.contains_key(id)).collect();
        s.store.threads.retain(|t| t.machine.as_deref() != Some(machine) || waiting.contains(&t.id));
        s.store.bots.retain(|b| b.device.as_deref() != Some(machine));
        s.store.groups.retain(|g| g.device.as_deref() != Some(machine));
        let tasks_before = s.store.tasks.len();
        s.store.tasks.retain(|t| t.device.as_deref() != Some(machine));
        let tasks_dropped = s.store.tasks.len() != tasks_before;
        drop(s);
        for id in ids {
            cx.emit(HubEvent::ThreadChanged(id));
        }
        if tasks_dropped {
            self.announce(HubEvent::TasksChanged, cx);
        }
        cx.notify();
    }

    /// Drop a thread; `propagate` also deletes it on the device it runs on.
    pub fn remove_thread(&mut self, id: u64, propagate: bool, cx: &mut Cx<Self>) {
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
            cx.emit(HubEvent::ThreadChanged(group));
        }
        self.sm().group_hops.remove(&id);
        self.sm().group_queue.remove(&id);
        self.sm().group_planning_tried.remove(&id);
        self.sm().group_turn_can_plan.remove(&id);
        self.sm().group_seen_backup.remove(&id);
        self.sm().active_peer_exchanges.remove(&id);
        let mut s = self.sm();
        if let Some(cancel) = s.cloud_cancels.remove(&id) {
            cancel.cancel();
        }
        if let Some(session) = s.sessions.remove(&id) {
            agl_bridge::backend(session.machine.as_deref()).close(session.id);
        }
        s.running.remove(&id);
        s.member_turns.remove(&id);
        s.remote_pending.remove(&id);
        s.remote_steer.remove(&id);
        s.recent_ends.remove(&id);
        s.tasks.remove(&id);
        s.tasks_seen_at.remove(&id);
        s.outbox.remove(&id);
        s.unloaded_remote.remove(&id);
        s.loading_remote.remove(&id);
        s.load_errors.remove(&id);
        s.remote_lru.remove(&id);
        if s.last_requested_remote == Some(id) {
            s.last_requested_remote = None;
        }
        if let Some(prompts) = s.pending_prompts.remove(&id) {
            for prompt in prompts {
                delete_pasted_images(&prompt.message.images);
            }
        }
        crate::remote_workspace::revoke_thread_grants(id);
        let thread_machine = s.thread(id).and_then(|t| t.machine.clone());
        if let Some(thread) = s.thread(id) {
            if thread.machine.is_none()
                && let Some(runner) = thread.agent_machine.clone()
            {
                agl_bridge::runtime().spawn(async move {
                    let _ = agl_bridge::backend_for(Some(&runner), crate::sync::SERVICE)
                        .call("remote_agent.cleanup_session", serde_json::json!({ "thread_id": id }))
                        .await;
                });
            }
            if let Some(machine) = thread.machine.as_deref().filter(|_| propagate) {
                crate::sync::deleted(machine, id, thread.project.clone().zip(thread.worktree.clone()));
            }
            delete_thread_files(thread);
            // Another machine's worktree is that machine's to remove, and
            // one another thread still works in stays.
            let shared = |w: &Worktree| s.store.threads.iter().any(|t| t.id != id && t.worktree.as_ref().is_some_and(|o| o.same(w)));
            if let Some(worktree) = thread.worktree.clone().filter(|w| thread.machine.is_none() && !shared(w)) {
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
        s.store.tasks.retain(|task| {
            let same_owner = match (&task.device, &thread_machine) {
                (None, machine) => crate::threads::kept_here(machine.as_deref()),
                (Some(device), Some(machine)) => device == machine,
                _ => false,
            };
            if !same_owner {
                return true;
            }
            match &task.target {
                Target::Thread(thread) => *thread != id,
                // A group goes with its chat, and its tasks with it.
                Target::Group(group) => entity.as_ref() != Some(group),
                Target::NewThread | Target::Bot(_) => true,
            }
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

    /// A bot created before local agent detection can run once an enabled
    /// agent becomes available. Saving its first default also updates chats
    /// that are still waiting for an agent.
    pub(crate) fn configure_pending_bots(&mut self, cx: &mut Cx<Self>) {
        let pending = {
            let s = self.s();
            let Some(Ok(agents)) = s.agents_cache.get(&None) else { return };
            let Some(agent) = bots::available_agent(agents, &s.store.enabled_agents, s.store.agent.as_deref()) else { return };
            s.store.bots.iter().filter(|bot| bot.device.is_none() && !bot.is_cloud() && bot.agent.is_empty()).map(|bot| {
                Bot { agent: agent.id.clone(), ..bot.clone() }
            }).collect::<Vec<_>>()
        };
        for bot in pending {
            self.save_bot(bot, cx);
        }
    }

    /// Import or refresh FastClaw cloud agents as local read-only bots.
    pub fn import_fastclaw_agents(
        &mut self,
        base_url: &str,
        agents: &[crate::fastclaw::RemoteAgent],
        requested_workspace: Option<String>,
        cx: &mut Cx<Self>,
    ) -> Vec<Bot> {
        let workspace = {
            let s = self.s();
            requested_workspace.filter(|id| {
                s.store
                    .workspaces
                    .iter()
                    .any(|w| w.device.is_none() && &w.id == id)
            })
        };
        let mut imported = Vec::with_capacity(agents.len());
        for remote in agents {
            let existing = self
                .s()
                .store
                .bots
                .iter()
                .find(|b| {
                    b.device.is_none()
                        && b.cloud.as_ref().is_some_and(|c| {
                            c.provider == crate::fastclaw::PROVIDER && c.agent_id == remote.id
                        })
                })
                .cloned();
            let model = (!remote.model.trim().is_empty()).then(|| remote.model.trim().to_string());
            let cloud = bots::CloudAgent {
                provider: crate::fastclaw::PROVIDER.to_string(),
                agent_id: remote.id.clone(),
                base_url: base_url.to_string(),
            };
            let bot = match existing {
                Some(mut bot) => {
                    bot.name = remote.title();
                    bot.description = remote.description.clone();
                    bot.agent = crate::fastclaw::PROVIDER.to_string();
                    bot.model = model;
                    bot.effort = None;
                    bot.cloud = Some(cloud);
                    bot
                }
                None => {
                    let hash = remote
                        .id
                        .bytes()
                        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
                    let (shape, color) = crate::bot_avatars::pick_default(hash);
                    let avatar = crate::bot_avatars::encode(shape.id, color.id);
                    Bot {
                        description: remote.description.clone(),
                        model,
                        workspace: workspace.clone(),
                        cloud: Some(cloud),
                        ..Bot::new(
                            remote.title(),
                            avatar,
                            crate::fastclaw::PROVIDER.to_string(),
                            "full".to_string(),
                        )
                    }
                }
            };
            let saved = bot.clone();
            self.save_bot(bot, cx);
            self.sync_bot_chat_model(&saved, cx);
            imported.push(saved);
        }
        imported
    }

    /// Create or update the local read-only Bot corresponding to a Grok Bot entry.
    pub fn sync_grok_bot(
        &mut self,
        entry: &crate::grok_bot::PublicBotEntry,
        requested_workspace: Option<String>,
        cx: &mut Cx<Self>,
    ) -> Bot {
        let workspace = {
            let s = self.s();
            requested_workspace.filter(|id| {
                s.store
                    .workspaces
                    .iter()
                    .any(|w| w.device.is_none() && &w.id == id)
            })
        };
        let existing = self
            .s()
            .store
            .bots
            .iter()
            .find(|b| {
                b.device.is_none()
                    && b.cloud.as_ref().is_some_and(|c| {
                        c.provider == crate::grok_bot::PROVIDER && c.agent_id == entry.id
                    })
            })
            .cloned();
        let cloud = bots::CloudAgent {
            provider: crate::grok_bot::PROVIDER.to_string(),
            agent_id: entry.id.clone(),
            base_url: entry.webhook_url.clone(),
        };
        let model = Some(entry.auth_mode.short_label().to_string());
        let bot = match existing {
            Some(mut bot) => {
                bot.name = entry.name.clone();
                bot.description = entry.description.clone();
                bot.agent = crate::grok_bot::PROVIDER.to_string();
                bot.model = model;
                bot.effort = None;
                bot.cloud = Some(cloud);
                bot
            }
            None => {
                let hash = entry
                    .id
                    .bytes()
                    .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
                let (shape, color) = crate::bot_avatars::pick_default(hash);
                let avatar = crate::bot_avatars::encode(shape.id, color.id);
                Bot {
                    description: entry.description.clone(),
                    model,
                    workspace,
                    cloud: Some(cloud),
                    ..Bot::new(
                        entry.name.clone(),
                        avatar,
                        crate::grok_bot::PROVIDER.to_string(),
                        "full".to_string(),
                    )
                }
            }
        };
        let saved = bot.clone();
        self.save_bot(bot, cx);
        self.sync_bot_chat_model(&saved, cx);
        saved
    }

    /// Delete the local read-only Bot backed by Grok Bot entry `entry_id`, if any.
    pub fn delete_grok_bot_by_entry(&mut self, entry_id: &str, cx: &mut Cx<Self>) -> Option<String> {
        let bot_id = self
            .s()
            .store
            .bots
            .iter()
            .find(|b| {
                b.device.is_none()
                    && b.is_grok_bot()
                    && b.cloud_agent_id() == Some(entry_id)
            })
            .map(|b| b.id.clone())?;
        self.delete_bot(&bot_id, cx);
        Some(bot_id)
    }

    /// Add a bot, or replace the one with its id. Its chats follow: the
    /// agent, model and access of the next turn, and the name.
    pub fn save_bot(&mut self, bot: Bot, cx: &mut Cx<Self>) {
        let mut s = self.sm();
        bots::write_profile(&bot);
        let previous = match s.store.bots.iter_mut().find(|b| b.id == bot.id) {
            Some(old) => Some(std::mem::replace(old, bot.clone())),
            None => {
                s.store.bots.insert(0, bot.clone());
                None
            }
        };
        let persona_changed = previous.as_ref().is_some_and(|old| bots::persona(old, "", bots::Setting::Private) != bots::persona(&bot, "", bots::Setting::Private));
        let folder_changed = previous.as_ref().is_some_and(|old| old.folder != bot.folder);
        let ids: Vec<u64> = s.store.threads.iter().filter(|t| t.machine.is_none() && t.bot.as_deref() == Some(&bot.id)).map(|t| t.id).collect();
        for id in ids {
            cx.emit(HubEvent::ThreadChanged(id));
            let busy = at_work(&s, id);
            let Some(thread) = s.thread_mut(id) else { continue };
            // Its chat is named after it, and its topics work in its folder.
            if thread.is_bot_chat() {
                thread.title = bot.name.clone();
                if let Some(group) = &mut thread.group {
                    group.folder = bot.folder.clone();
                }
                update_private_chat_defaults(thread, previous.as_ref(), &bot);
                continue;
            }
            let private = thread.member_of;
            if busy {
                continue;
            }
            // New instructions take a new session, which starts with them,
            // and a new folder one there; the agent resumes its conversation.
            let private_topic = private.and_then(|c| s.thread(c)).is_some_and(|t| t.is_bot_chat());
            let moved = folder_changed && private_topic;
            if (persona_changed || moved) && let Some(session) = s.sessions.remove(&id) {
                agl_bridge::backend(session.machine.as_deref()).close(session.id);
            }
            if private_topic {
                // Let the next turn compare this topic with its private chat
                // and reconfigure its existing named session when necessary.
                continue;
            }
            let Some(thread) = s.thread_mut(id) else { continue };
            set_bot_model(thread, &bot.agent, &bot.model);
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

    /// Push a bot's explicitly saved agent/model/effort onto its local private
    /// chat thread(s), even if the chat previously diverged from the bot.
    pub(crate) fn sync_bot_chat_model(&mut self, bot: &Bot, cx: &mut Cx<Self>) {
        let mut s = self.sm();
        let mut changed = Vec::new();
        for thread in s
            .store
            .threads
            .iter_mut()
            .filter(|t| t.machine.is_none() && t.is_bot_chat() && t.bot.as_deref() == Some(&bot.id))
        {
            if thread.agent != bot.agent || thread.model != bot.model || thread.effort != bot.effort {
                set_bot_model(thread, &bot.agent, &bot.model);
                thread.effort.clone_from(&bot.effort);
                changed.push(thread.id);
            }
        }
        if !changed.is_empty() {
            s.store.save();
            drop(s);
            for id in changed {
                cx.emit(HubEvent::ThreadChanged(id));
            }
            cx.notify();
        }
    }

    /// Push a bot's explicitly saved access level onto its local private chat
    /// thread(s), even if the chat previously diverged from the bot.
    pub(crate) fn sync_bot_chat_access(&mut self, bot: &Bot, cx: &mut Cx<Self>) {
        let mut s = self.sm();
        let mut changed = Vec::new();
        for thread in s
            .store
            .threads
            .iter_mut()
            .filter(|t| t.machine.is_none() && t.is_bot_chat() && t.bot.as_deref() == Some(&bot.id))
        {
            if thread.access != bot.access {
                thread.access.clone_from(&bot.access);
                changed.push(thread.id);
            }
        }
        if !changed.is_empty() {
            s.store.save();
            drop(s);
            for id in changed {
                cx.emit(HubEvent::ThreadChanged(id));
            }
            cx.notify();
        }
    }

    /// Delete bot `id`, its private chats, and its place in group chats.
    pub fn delete_bot(&mut self, id: &str, cx: &mut Cx<Self>) {
        let threads: Vec<u64> = self
            .s()
            .store
            .threads
            .iter()
            .filter(|t| t.machine.is_none() && t.bot.as_deref() == Some(id))
            .map(|t| t.id)
            .collect();
        for thread in threads {
            self.remove_thread(thread, false, cx);
        }
        let mut s = self.sm();
        s.store.bots.retain(|b| !(b.device.is_none() && b.id == id));
        // Its memory, its chats' folders and their transcripts.
        let _ = std::fs::remove_dir_all(crate::paths::bot_dir(id));
        for thread in s.store.threads.iter_mut().filter(|t| t.machine.is_none()) {
            if let Some(group) = &mut thread.group {
                if group.bots.iter().any(|bot| bot == id) { cx.emit(HubEvent::ThreadChanged(thread.id)); }
                group.bots.retain(|b| b != id);
                group.members.remove(id);
                group.seen.remove(id);
            }
        }
        let bots: Vec<Bot> = s.store.bots.iter().filter(|b| b.device.is_none()).cloned().collect();
        for group in s.store.groups.iter_mut().filter(|g| g.device.is_none() && g.bots.iter().any(|b| b == id)) {
            group.bots.retain(|b| b != id);
            bots::write_group_profile(group, &bots);
        }
        // Its own routines, and the tasks that talk to it, go with it.
        s.store.tasks.retain(|task| {
            task.device.is_some()
                || (task.target != Target::Bot(id.to_string()) && task.owner != tasks::Owner::Bot(id.to_string()))
        });
        s.store.save();
        drop(s);
        self.announce(HubEvent::TasksChanged, cx);
        cx.notify();
    }

    /// The private chat with `bot`: a bot has one, made the first time.
    pub fn bot_chat(&mut self, bot: &str, cx: &mut Cx<Self>) -> Option<u64> {
        let existing = self
            .s()
            .store
            .threads
            .iter()
            .filter(|t| t.machine.is_none() && t.is_bot_chat() && t.group.is_some() && t.bot.as_deref() == Some(bot))
            .max_by_key(|t| (!t.settled, t.updated_at, t.id))
            .map(|t| t.id);
        if let Some(id) = existing {
            let seeded = {
                let mut s = self.sm();
                let bot = s.store.bot(bot).filter(|b| b.device.is_none()).cloned();
                let seeded = bot
                    .as_ref()
                    .and_then(|bot| s.thread_mut(id).map(|thread| ensure_bot_greeting(thread, bot)))
                    .unwrap_or(false);
                if seeded {
                    s.store.save();
                }
                seeded
            };
            if seeded {
                cx.emit(HubEvent::ThreadChanged(id));
                cx.notify();
            }
            return Some(id);
        }
        let mut s = self.sm();
        let bot = s.store.bot(bot).filter(|b| b.device.is_none())?.clone();
        let mut thread = bot_chat_thread(&bot);
        ensure_bot_greeting(&mut thread, &bot);
        // In the bot's workspace, as its chats belong there.
        thread.workspace = s.store.bot_workspace(&bot).map(|w| w.id.clone());
        let id = thread.id;
        s.store.threads.insert(0, thread);
        s.store.save();
        drop(s);
        cx.emit(HubEvent::ThreadChanged(id));
        cx.notify();
        Some(id)
    }

    /// Mirror a bot returned from a remote RPC right away, without waiting for
    /// the next poll round.
    pub(crate) fn apply_remote_bot(&mut self, machine: String, mut bot: Bot, cx: &mut Cx<Self>) {
        bot.device = Some(machine.clone());
        let mut s = self.sm();
        let previous = match s
            .store
            .bots
            .iter_mut()
            .find(|b| b.id == bot.id && b.device.as_deref() == Some(machine.as_str()))
        {
            Some(existing) => Some(std::mem::replace(existing, bot.clone())),
            None => {
                s.store.bots.insert(0, bot.clone());
                None
            }
        };
        let model_changed = previous
            .as_ref()
            .is_some_and(|old| old.agent != bot.agent || old.model != bot.model || old.effort != bot.effort);
        let access_changed = previous.as_ref().is_some_and(|old| old.access != bot.access);
        let mut changed_threads = Vec::new();
        for thread in s.store.threads.iter_mut().filter(|t| {
            t.machine.as_deref() == Some(machine.as_str())
                && t.is_bot_chat()
                && t.bot.as_deref() == Some(&bot.id)
        }) {
            thread.title = bot.name.clone();
            if model_changed && !bot.agent.is_empty() {
                set_bot_model(thread, &bot.agent, &bot.model);
                thread.effort.clone_from(&bot.effort);
            }
            if access_changed && !bot.access.is_empty() {
                thread.access.clone_from(&bot.access);
            }
            changed_threads.push(thread.id);
        }
        drop(s);
        for id in changed_threads {
            cx.emit(HubEvent::ThreadChanged(id));
        }
        cx.notify();
    }

    /// Drop a remote bot and its mirrored threads immediately after deletion.
    pub(crate) fn apply_remote_bot_deleted(&mut self, machine: &str, id: &str, cx: &mut Cx<Self>) {
        let threads: Vec<u64> = self
            .s()
            .store
            .threads
            .iter()
            .filter(|t| t.machine.as_deref() == Some(machine) && t.bot.as_deref() == Some(id))
            .map(|t| t.id)
            .collect();
        for thread in threads {
            live::forget(machine, thread);
            self.remove_thread(thread, false, cx);
        }
        let mut s = self.sm();
        s.store.bots.retain(|b| !(b.id == id && b.device.as_deref() == Some(machine)));
        let mut changed_groups = Vec::new();
        for thread in s.store.threads.iter_mut().filter(|t| t.machine.as_deref() == Some(machine)) {
            if let Some(group) = &mut thread.group {
                if group.bots.iter().any(|b| b == id) {
                    changed_groups.push(thread.id);
                }
                group.bots.retain(|b| b != id);
                group.members.remove(id);
                group.seen.remove(id);
            }
        }
        for group in s.store.groups.iter_mut().filter(|g| g.device.as_deref() == Some(machine)) {
            group.bots.retain(|b| b != id);
        }
        drop(s);
        for tid in changed_groups {
            cx.emit(HubEvent::ThreadChanged(tid));
        }
        cx.notify();
    }

    /// Mirror a bot/group chat thread returned from a remote RPC right away.
    pub(crate) fn apply_remote_bot_thread(&mut self, machine: String, mut thread: Thread, cx: &mut Cx<Self>) {
        let id = thread.id;
        let mut s = self.sm();
        let name = s.machine_name(&machine, None);
        thread.machine = Some(machine.clone());
        thread.machine_name = Some(name);
        match s.thread_mut(id) {
            Some(existing) if existing.machine.as_deref() == Some(machine.as_str()) => {
                thread.items = std::mem::take(&mut existing.items);
                *existing = thread;
            }
            Some(_) => return,
            None => s.store.threads.insert(0, thread),
        }
        if let Some(t) = s.thread(id) {
            live::applied(&machine, t);
        }
        s.store.ensure_workspaces(&remote::this_name());
        drop(s);
        cx.emit(HubEvent::ThreadChanged(id));
        cx.notify();
    }

    /// Mirror a remote group and its chat thread returned from `groups.save`.
    pub(crate) fn apply_remote_group(&mut self, machine: String, mut group: bots::Group, thread: Option<Thread>, cx: &mut Cx<Self>) {
        group.device = Some(machine.clone());
        {
            let mut s = self.sm();
            match s
                .store
                .groups
                .iter_mut()
                .find(|g| g.id == group.id && g.device.as_deref() == Some(machine.as_str()))
            {
                Some(existing) => *existing = group,
                None => s.store.groups.insert(0, group),
            }
        }
        if let Some(thread) = thread {
            self.apply_remote_bot_thread(machine, thread, cx);
        } else {
            cx.notify();
        }
    }

    /// Add a group, or change the one with its id, and keep its chat in
    /// step: named after it, with its bots, working in its folder. A bot
    /// taken out leaves its work behind; one still in starts a new session
    /// (resuming its conversation) when the rules or folder changed. The id
    /// of its chat, made for a new group in `workspace`.
    pub fn save_group(&mut self, group: bots::Group, workspace: Option<String>, cx: &mut Cx<Self>) -> u64 {
        let (chat, gone) = {
            let mut s = self.sm();
            let old = s.store.groups.iter().find(|g| g.device.is_none() && g.id == group.id).cloned();
            match s.store.groups.iter_mut().find(|g| g.device.is_none() && g.id == group.id) {
                Some(slot) => *slot = group.clone(),
                None => s.store.groups.insert(0, group.clone()),
            }
            let members: Vec<Bot> = group
                .bots
                .iter()
                .filter_map(|b| s.store.bot(b).filter(|bot| bot.device.is_none()).cloned())
                .collect();
            bots::write_group_profile(&group, &members);
            let existing = s
                .store
                .threads
                .iter()
                .find(|t| {
                    t.machine.is_none()
                        && t.is_group_chat()
                        && t.group.as_ref().and_then(|c| c.group.as_deref()) == Some(group.id.as_str())
                })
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
                    let (gone, prev_chat_folder) = {
                        let thread = s.thread_mut(id).expect("the chat is there");
                        thread.title = group.name.clone();
                        let chat = thread.group.as_mut().expect("a chat");
                        let gone: Vec<u64> = chat.members.iter().filter(|(bot, _)| !group.bots.contains(bot)).map(|(_, m)| *m).collect();
                        chat.members.retain(|bot, _| group.bots.contains(bot));
                        chat.seen.retain(|bot, _| group.bots.contains(bot));
                        chat.bots = group.bots.clone();
                        let prev = std::mem::replace(&mut chat.folder, group.folder.clone());
                        (gone, prev)
                    };
                    let folder_changed =
                        old.as_ref().is_some_and(|old| old.folder != group.folder) || prev_chat_folder != group.folder;
                    let renewed = folder_changed || old.as_ref().is_some_and(|old| old.rules != group.rules);
                    if renewed {
                        let members: Vec<u64> =
                            s.store.threads.iter().filter(|t| t.member_of == Some(id)).map(|t| t.id).collect();
                        let mut retired = HashSet::new();
                        for member in members {
                            if at_work(&s, member) {
                                if folder_changed {
                                    s.stale_members.insert(member);
                                }
                            } else {
                                retired.insert(member);
                                if let Some(session) = s.sessions.remove(&member) {
                                    agl_bridge::backend(session.machine.as_deref()).close(session.id);
                                }
                            }
                        }
                        if folder_changed && !retired.is_empty() {
                            if let Some(chat) = s.thread_mut(id).and_then(|t| t.group.as_mut()) {
                                chat.members.retain(|_, m| !retired.contains(m));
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
        cx.emit(HubEvent::ThreadChanged(chat));
        cx.notify();
        chat
    }

    /// The user (or a scheduled task, for them) writes in chat `id`: a bot's
    /// chat has its bot answer; a group's is routed by `agc-core` (deterministic
    /// `@mention`/`@all`/bare-name fast-path, else elected healthy Acting Leader
    /// with single-shot `<agc-plan>` semantic scheduling and automatic failover).
    pub fn send_to_group(&mut self, id: u64, message: UserMessage, cx: &mut Cx<Self>) -> Vec<String> {
        let (targets, dispatch_order) = {
            let mut s = self.sm();
            let Some(thread) = s.thread(id) else { return Vec::new() };
            let Some(group) = &thread.group else { return Vec::new() };
            let members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
            let (targets, dispatch_order): (Vec<agc_core::RouteTarget>, bots::DispatchOrder) = if thread.bot.is_some() {
                // A private chat: the bot answers whatever is said.
                (
                    group
                        .bots
                        .iter()
                        .map(|b| agc_core::RouteTarget {
                            member_id: b.clone(),
                            addressed: true,
                            can_plan: false,
                            reason: agc_core::RouteReason::PrivateChat,
                        })
                        .collect(),
                    bots::DispatchOrder::Sequential,
                )
            } else {
                let group_def = group.group.as_deref().and_then(|gid| s.store.group(gid));
                let hops = s.group_hops.get(&id).copied().unwrap_or(bots::MAX_BOT_HOPS);
                let agc_room = bots::build_agc_room(
                    &thread.title,
                    group_def,
                    group,
                    &members,
                    hops,
                    thread.chat_workspace(),
                    &s.bot_health,
                );
                let agc_msg = agc_core::RoomMessage::user(message.text.clone())
                    .with_attachments(message.images.clone());
                let decision = agc_core::Router::route_user_message(&agc_room, &agc_msg);
                (decision.targets, decision.dispatch_order)
            };
            let thread = s.thread_mut(id).expect("the thread is there");
            crate::im_bridge::note_user_message(id, message.im_source.as_ref());
            let mut said = GroupMessage::user(message.text, message.images);
            said.task = message.task;
            said.im_source = message.im_source;
            let chat = thread.group.as_mut().expect("a group");
            chat.messages.push(said);
            chat.last_question_by = None;
            thread.updated_at = crate::threads::now_secs();
            s.group_hops.insert(id, bots::MAX_BOT_HOPS);
            s.group_planning_tried.remove(&id);
            (targets, dispatch_order)
        };
        let turns = self.dispatch_group_targets(id, targets, dispatch_order, true, cx);
        if turns.is_empty() {
            self.s().store.save();
        }
        cx.emit(HubEvent::ThreadChanged(id));
        cx.notify();
        turns
    }

    fn has_queued_group_members(&self, id: u64) -> bool {
        self.s().group_queue.get(&id).is_some_and(|q| !q.is_empty())
    }

    /// Dispatch a set of [`agc_core::RouteTarget`]s either sequentially (via `group_queue`)
    /// or concurrently (`DispatchOrder::Parallel`).
    fn dispatch_group_targets(
        &mut self,
        id: u64,
        targets: Vec<agc_core::RouteTarget>,
        dispatch_order: bots::DispatchOrder,
        replace_queue: bool,
        cx: &mut Cx<Self>,
    ) -> Vec<String> {
        if dispatch_order == bots::DispatchOrder::Parallel {
            if replace_queue {
                self.sm().group_queue.remove(&id);
            }
            return targets
                .into_iter()
                .filter_map(|t| self.wake_member(id, &t.member_id, t.addressed, t.can_plan, cx))
                .collect();
        }
        if targets.len() <= 1 && replace_queue {
            self.sm().group_queue.remove(&id);
            return targets
                .into_iter()
                .filter_map(|t| self.wake_member(id, &t.member_id, t.addressed, t.can_plan, cx))
                .collect();
        }
        {
            let mut s = self.sm();
            let queue = s.group_queue.entry(id).or_default();
            if replace_queue {
                queue.clear();
                for target in targets {
                    if !queue.iter().any(|q| q.member_id == target.member_id) {
                        queue.push_back(target);
                    }
                }
            } else {
                for target in targets.into_iter().rev() {
                    queue.retain(|q| q.member_id != target.member_id);
                    queue.push_front(target);
                }
            }
        }
        self.advance_group_queue(id, cx).into_iter().collect()
    }

    /// Wake the next queued member in a sequential group chat, skipping any
    /// entry that has nothing new to read.
    fn advance_group_queue(&mut self, id: u64, cx: &mut Cx<Self>) -> Option<String> {
        loop {
            let next = {
                let mut s = self.sm();
                let popped = s.group_queue.get_mut(&id).and_then(VecDeque::pop_front);
                if s.group_queue.get(&id).is_some_and(VecDeque::is_empty) {
                    s.group_queue.remove(&id);
                }
                popped
            };
            let target = next?;
            if let Some(turn_id) = self.wake_member(id, &target.member_id, target.addressed, target.can_plan, cx) {
                return Some(turn_id);
            }
        }
    }

    /// Give `bot` the messages of group `id` it has not seen, in its member
    /// thread (made on first use), for it to answer; the turn asked of it.
    fn wake_member(&mut self, id: u64, bot: &str, mentioned: bool, can_plan: bool, cx: &mut Cx<Self>) -> Option<String> {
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
            let images: Vec<std::path::PathBuf> = new
                .iter()
                .filter(|m| m.from.as_deref() != Some(bot))
                .flat_map(|m| m.images.clone())
                .collect();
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
                let group_def = group.group.as_deref().and_then(|gid| s.store.group(gid));
                let text = bots::group_prompt_with_agc(
                    &title,
                    group_def,
                    &me,
                    &refs,
                    earlier,
                    new,
                    mentioned,
                    can_plan,
                    &s.bot_health,
                    &shared,
                );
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
                s.group_turn_can_plan.insert(member, can_plan);
                s.group_seen_backup.insert(member, from);
                (member, UserMessage { text, images, ..Default::default() })
            }
        };
        Some(self.enqueue(member, message, cx))
    }

    /// A bot's thread `id` finished a turn: what it asked to remember goes
    /// to its memory, or in a group chat to the group's (and out of the
    /// answer either way).
    fn bot_turn_ended(&mut self, id: u64, work_start: Option<usize>) {
        let mut s = self.sm();
        let Some(thread) = s.thread(id) else { return };
        let Some(bot) = thread.bot.clone() else { return };
        if s.store.bot(&bot).is_some_and(Bot::is_cloud) {
            return;
        }
        let chat = thread.member_of;
        let group_chat = chat.and_then(|c| s.thread(c)).filter(|t| t.is_group_chat());
        let group = group_chat.and_then(|t| t.group.as_ref()?.group.clone());
        let Some(thread) = s.thread_mut(id) else { return };
        let start = work_start.unwrap_or_else(|| thread.items.iter().rposition(|i| matches!(i, ChatItem::User(_))).map_or(0, |ix| ix + 1));
        let (mut shared, mut mine) = (Vec::new(), Vec::new());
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
                }
            }
        }
        match group {
            Some(group) => bots::remember_at(&bots::group_memory_path(&group), &shared),
            None => mine.append(&mut shared),
        }
        bots::remember(&bot, &mine);
        s.store.save();
    }

    /// Member thread `id` finished a turn: handle silent `<agc-plan>` directives,
    /// health tracking & leader failover, attach any private peer exchanges, post replies,
    /// or advance the turn queue on `[PASS]`.
    fn member_turn_ended(&mut self, id: u64, start: usize, cx: &mut Cx<Self>) {
        let (chat, bot, private, message, can_plan, prev_seen, exchanges) = {
            let mut s = self.sm();
            let can_plan = s.group_turn_can_plan.remove(&id).unwrap_or(false);
            let prev_seen = s.group_seen_backup.remove(&id);
            let exchanges = s.active_peer_exchanges.remove(&id).unwrap_or_default();
            let Some(member) = s.thread(id) else { return };
            let (Some(chat), Some(bot)) = (member.member_of, member.bot.as_deref()) else { return };
            let private = s.thread(chat).is_some_and(Thread::is_bot_chat);
            let mut message = member_reply(&member.items, member.id, start..member.items.len(), bot, private);
            if message.is_none() && !exchanges.is_empty() {
                let mut m = GroupMessage::bot(bot, String::new(), false);
                m.thread = Some(member.id);
                m.work = Some(start..member.items.len());
                message = Some(m);
            }
            if let Some(m) = message.as_mut() {
                m.direct_messages = exchanges.clone();
            }
            let bot_owned = bot.to_owned();
            if s.stale_members.remove(&id) {
                if let Some(session) = s.sessions.remove(&id) {
                    agl_bridge::backend(session.machine.as_deref()).close(session.id);
                }
                if let Some(group) = s.thread_mut(chat).and_then(|t| t.group.as_mut())
                    && group.members.get(&bot_owned) == Some(&id)
                {
                    group.members.remove(&bot_owned);
                }
            }
            (chat, bot_owned, private, message, can_plan, prev_seen, exchanges)
        };
        let _ = exchanges;
        match message {
            Some(mut message) => {
                if message.error {
                    if private {
                        self.post_to_group(chat, &bot, message, cx);
                    } else {
                        self.handle_group_member_failure(chat, &bot, can_plan, prev_seen, message.text, cx);
                    }
                    return;
                }

                // Mark healthy on any successful non-error turn.
                agc_core::mark_healthy(&mut self.sm().bot_health, &bot);

                // Check for acting leader's silent `<agc-plan ... />` directive.
                if !private && can_plan {
                    let parsed = {
                        let s = self.s();
                        s.thread(chat).and_then(|t| {
                            let group = t.group.as_ref()?;
                            let group_def = group.group.as_deref().and_then(|gid| s.store.group(gid));
                            let members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
                            let agc_room = bots::build_agc_room(
                                &t.title,
                                group_def,
                                group,
                                &members,
                                bots::MAX_BOT_HOPS,
                                t.chat_workspace(),
                                &s.bot_health,
                            );
                            agc_core::extract_plan(&message.text, &agc_room.members, &s.bot_health, agc_core::now_secs())
                        })
                    };
                    if let Some(plan) = parsed {
                        if plan.cleaned_text.is_empty() {
                            // Pure silent scheduling: rewind `seen` so the leader can still participate
                            // if `@all` includes itself, and suppress posting any leader relay bubble.
                            if let Some(prev) = prev_seen {
                                let mut s = self.sm();
                                if let Some(group) = s.thread_mut(chat).and_then(|t| t.group.as_mut()) {
                                    group.seen.insert(bot.clone(), prev);
                                }
                            }
                            let _ = self.dispatch_group_targets(chat, plan.targets, plan.dispatch_order, true, cx);
                            self.s().store.save();
                            cx.emit(HubEvent::ThreadChanged(chat));
                            cx.notify();
                            return;
                        } else {
                            message.text = plan.cleaned_text;
                            {
                                let mut s = self.sm();
                                if let Some(thread) = s.thread_mut(chat) {
                                    thread.updated_at = crate::threads::now_secs();
                                    if let Some(group) = thread.group.as_mut() {
                                        group.messages.push(message);
                                        if group.seen.get(&bot).copied() == Some(group.messages.len() - 1) {
                                            group.seen.insert(bot.clone(), group.messages.len());
                                        }
                                    }
                                }
                                save_group_transcript(&s, chat);
                            }
                            let _ = self.dispatch_group_targets(chat, plan.targets, plan.dispatch_order, false, cx);
                            self.s().store.save();
                            cx.emit(HubEvent::ThreadChanged(chat));
                            cx.emit(HubEvent::TurnFinished);
                            cx.notify();
                            return;
                        }
                    }
                }

                self.post_to_group(chat, &bot, message, cx);
            }
            None => {
                agc_core::mark_healthy(&mut self.sm().bot_health, &bot);
                // The member replied `[PASS]` (or stayed silent): still advance
                // any queued members waiting their turn.
                if self.has_queued_group_members(chat) {
                    let _ = self.advance_group_queue(chat, cx);
                }
            }
        }
    }

    /// A member's prompt could not be sent: update health, perform leader failover if applicable,
    /// or post the failure to the group and continue the queue.
    fn member_failed(&mut self, id: u64, turn_id: &str, error: String, cx: &mut Cx<Self>) {
        let (group_id, bot, private, can_plan, prev_seen) = {
            let mut s = self.sm();
            let can_plan = s.group_turn_can_plan.remove(&id).unwrap_or(false);
            let prev_seen = s.group_seen_backup.remove(&id);
            if let Some(prompts) = s.pending_prompts.get_mut(&id) {
                prompts.retain(|p| p.turn_id != turn_id);
                if prompts.is_empty() {
                    s.pending_prompts.remove(&id);
                }
            }
            let Some((group_id, bot)) = s.thread(id).and_then(|t| Some((t.member_of?, t.bot.clone()?))) else {
                return;
            };
            let private = s.thread(group_id).is_some_and(Thread::is_bot_chat);
            (group_id, bot, private, can_plan, prev_seen)
        };
        if private {
            let message = GroupMessage::bot(&bot, error, true);
            self.post_to_group(group_id, &bot, message, cx);
        } else {
            self.handle_group_member_failure(group_id, &bot, can_plan, prev_seen, error, cx);
        }
        self.dispatch_prompt(id, false, cx);
    }

    /// Circuit-break a failed group member and automatically fail over to the next
    /// healthy acting leader when a planning turn fails.
    fn handle_group_member_failure(
        &mut self,
        group_id: u64,
        bot: &str,
        can_plan: bool,
        prev_seen: Option<usize>,
        error: String,
        cx: &mut Cx<Self>,
    ) {
        let now = agc_core::now_secs();
        let next_leader: Option<String> = {
            let mut s = self.sm();
            agc_core::mark_failed(&mut s.bot_health, bot, &error, now);
            if can_plan {
                let tried = s.group_planning_tried.entry(group_id).or_default();
                if !tried.iter().any(|b| b == bot) {
                    tried.push(bot.to_string());
                }
                let excluded = tried.clone();
                if let Some(prev) = prev_seen
                    && let Some(group) = s.thread_mut(group_id).and_then(|t| t.group.as_mut())
                {
                    group.seen.insert(bot.to_string(), prev);
                }
                s.thread(group_id).and_then(|t| {
                    let group = t.group.as_ref()?;
                    let group_def = group.group.as_deref().and_then(|gid| s.store.group(gid));
                    let members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
                    let agc_room = bots::build_agc_room(
                        &t.title,
                        group_def,
                        group,
                        &members,
                        bots::MAX_BOT_HOPS,
                        t.chat_workspace(),
                        &s.bot_health,
                    );
                    agc_room.elect_leader(now, &excluded, false).map(str::to_string)
                })
            } else {
                None
            }
        };

        if let Some(next_id) = next_leader {
            // Silent leader failover: hand off scheduling/answering to the next healthy member.
            let _ = self.wake_member(group_id, &next_id, true, true, cx);
            cx.emit(HubEvent::ThreadChanged(group_id));
            cx.notify();
            return;
        }

        let message = GroupMessage::bot(bot, error, true);
        self.post_to_group(group_id, bot, message, cx);

        // If a non-leader worker failed and the queue is empty, let the healthy acting
        // leader step in once (if hop budget allows) so the user isn't left stranded.
        if !can_plan && !self.has_queued_group_members(group_id) {
            let fallback_leader: Option<String> = {
                let mut s = self.sm();
                let hops = s.group_hops.get(&group_id).copied().unwrap_or(0);
                if hops == 0 {
                    None
                } else {
                    let leader = s.thread(group_id).and_then(|t| {
                        let group = t.group.as_ref()?;
                        let group_def = group.group.as_deref().and_then(|gid| s.store.group(gid));
                        let members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
                        let agc_room = bots::build_agc_room(
                            &t.title,
                            group_def,
                            group,
                            &members,
                            hops,
                            t.chat_workspace(),
                            &s.bot_health,
                        );
                        agc_room
                            .elect_leader(now, &[bot.to_string()], false)
                            .map(str::to_string)
                    });
                    if leader.is_some()
                        && let Some(h) = s.group_hops.get_mut(&group_id)
                    {
                        *h = h.saturating_sub(1);
                    }
                    leader
                }
            };
            if let Some(leader_id) = fallback_leader {
                let _ = self.wake_member(group_id, &leader_id, true, false, cx);
            }
        }
    }

    fn post_to_group(&mut self, group_id: u64, bot: &str, message: GroupMessage, cx: &mut Cx<Self>) {
        let im_notify = {
            let s = self.s();
            s.thread(group_id).and_then(|thread| {
                let bot_name = s
                    .store
                    .bot(bot)
                    .map(|b| b.name.clone())
                    .unwrap_or_else(|| bot.to_string());
                if let Some(ref bot_id) = thread.bot {
                    Some(("bot".to_string(), bot_id.clone(), bot_name, false))
                } else {
                    thread
                        .group
                        .as_ref()
                        .and_then(|g| g.group.clone())
                        .map(|gid| ("group".to_string(), gid, bot_name, true))
                }
            })
        };
        let im_message = message.clone();
        let (wake, dispatch_order): (Vec<agc_core::RouteTarget>, bots::DispatchOrder) = {
            let mut s = self.sm();
            let Some(thread) = s.thread(group_id) else { return };
            let Some(group) = thread.group.as_ref() else { return };
            let members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
            let group_def = group.group.as_deref().and_then(|gid| s.store.group(gid));
            let hops = s.group_hops.get(&group_id).copied().unwrap_or(0);
            let decision = if message.error || message.work_only() {
                agc_core::RouteDecision::default()
            } else {
                let agc_room = bots::build_agc_room(
                    &thread.title,
                    group_def,
                    group,
                    &members,
                    hops,
                    thread.chat_workspace(),
                    &s.bot_health,
                );
                let agc_msg = bots::to_agc_message(&message);
                agc_core::Router::route_agent_message(&agc_room, bot, &agc_msg)
            };
            let is_question = !message.error
                && !message.work_only()
                && decision.targets.is_empty()
                && agc_core::looks_like_question(&message.text);
            let thread = s.thread_mut(group_id).expect("the group is there");
            thread.updated_at = crate::threads::now_secs();
            let group = thread.group.as_mut().expect("a group");
            group.messages.push(message);
            // It has seen what it wrote.
            if group.seen.get(bot).copied() == Some(group.messages.len() - 1) {
                group.seen.insert(bot.to_string(), group.messages.len());
            }
            if is_question {
                group.last_question_by = Some(bot.to_string());
            } else if !decision.targets.is_empty() {
                group.last_question_by = None;
            }
            if !s.is_shown(group_id) {
                s.unread.insert(group_id);
            }
            save_group_transcript(&s, group_id);
            let hops_entry = s.group_hops.entry(group_id).or_insert(0);
            *hops_entry = hops_entry.saturating_sub(decision.hops_consumed);
            (decision.targets, decision.dispatch_order)
        };
        if !wake.is_empty() {
            let _ = self.dispatch_group_targets(group_id, wake, dispatch_order, false, cx);
        } else if self.has_queued_group_members(group_id) {
            let _ = self.advance_group_queue(group_id, cx);
        }
        self.s().store.save();
        if let Some((target_kind, target_id, bot_name, is_group)) = im_notify {
            crate::im_bridge::notify_group_reply(
                group_id,
                &target_kind,
                &target_id,
                &bot_name,
                is_group,
                &im_message,
            );
        }
        cx.emit(HubEvent::ThreadChanged(group_id));
        cx.emit(HubEvent::TurnFinished);
        cx.notify();
    }

    /// Stop every bot working in group chat `id`, and what is queued for them.
    pub fn stop_group(&mut self, id: u64, cx: &mut Cx<Self>) {
        let members: Vec<u64> = self
            .s()
            .thread(id)
            .and_then(|t| t.group.as_ref())
            .map(|g| g.members.values().copied().collect())
            .unwrap_or_default();
        self.sm().group_hops.insert(id, 0);
        self.sm().group_queue.remove(&id);
        self.sm().group_planning_tried.remove(&id);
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

    // ---- Scheduled tasks ----------------------------------------------------

    /// Add a task, or replace the one with its id. Its next run is worked
    /// out again unless neither its schedule nor its switch changed.
    pub fn save_task(&mut self, mut task: ScheduledTask, cx: &mut Cx<Self>) {
        let remote_device = task.device.clone().or_else(|| {
            (!crate::threads::kept_here(task.context.machine.as_deref()))
                .then(|| task.context.machine.clone())
                .flatten()
        });
        if let Some(machine) = remote_device {
            let (exists, name) = {
                let mut s = self.sm();
                let name = s.machine_name(&machine, task.context.machine_name.as_deref());
                let existing = s
                    .store
                    .tasks
                    .iter()
                    .position(|t| t.id == task.id && t.device.as_deref() == Some(machine.as_str()));
                task.device = Some(machine.clone());
                task.context.machine = Some(machine.clone());
                task.context.machine_name = Some(name.clone());
                if let Some(ix) = existing {
                    let unchanged = s.store.tasks[ix].schedule == task.schedule
                        && s.store.tasks[ix].enabled == task.enabled;
                    if !unchanged {
                        task.reschedule(chrono::Local::now().timestamp());
                    }
                    s.store.tasks[ix] = task.clone();
                }
                (existing.is_some(), name)
            };
            if exists {
                self.announce(HubEvent::TasksChanged, cx);
            }
            let (method, params) = if exists {
                (
                    "tasks.update",
                    serde_json::json!({
                        "id": task.id,
                        "title": task.title,
                        "prompt": task.prompt,
                        "schedule": task.schedule,
                        "target": task.target,
                        "enabled": task.enabled,
                        "fresh": task.fresh,
                        "missed": task.missed,
                    }),
                )
            } else {
                (
                    "tasks.create",
                    serde_json::json!({
                        "title": task.title,
                        "prompt": task.prompt,
                        "schedule": task.schedule,
                        "target": task.target,
                        "enabled": task.enabled,
                        "fresh": task.fresh,
                        "missed": task.missed,
                        "project": task.context.project,
                        "workspace": task.context.workspace,
                        "agent": task.context.agent,
                        "access": task.context.access,
                        "model": task.context.model,
                        "effort": task.context.effort,
                    }),
                )
            };
            Self::call_remote_task(machine, name, method, params);
            return;
        }
        {
            let mut s = self.sm();
            let existing = s.store.tasks.iter().position(|t| t.id == task.id && t.device.is_none());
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
        let remote = {
            let mut s = self.sm();
            let remote = s
                .store
                .tasks
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| {
                    t.device
                        .clone()
                        .map(|m| (m.clone(), s.machine_name(&m, t.context.machine_name.as_deref())))
                });
            s.store.tasks.retain(|task| task.id != id);
            if remote.is_none() {
                s.task_runs.retain(|_, run| run.0 != id);
                // Its runs' records go with its row.
                s.task_rows.remove(id);
                s.store.save();
            }
            remote
        };
        if let Some((machine, name)) = remote {
            Self::call_remote_task(machine, name, "tasks.delete", serde_json::json!({ "id": id }));
        }
        self.announce(HubEvent::TasksChanged, cx);
    }

    /// Pause a task or let it run again, from now.
    pub fn set_task_enabled(&mut self, id: &str, enabled: bool, cx: &mut Cx<Self>) {
        let remote = {
            let mut s = self.sm();
            let remote = s
                .store
                .tasks
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| {
                    t.device
                        .clone()
                        .map(|m| (m.clone(), s.machine_name(&m, t.context.machine_name.as_deref())))
                });
            let Some(task) = s.store.tasks.iter_mut().find(|task| task.id == id) else { return };
            task.enabled = enabled;
            task.reschedule(chrono::Local::now().timestamp());
            if remote.is_none() {
                s.store.save();
            }
            remote
        };
        if let Some((machine, name)) = remote {
            Self::call_remote_task(
                machine,
                name,
                "tasks.update",
                serde_json::json!({ "id": id, "enabled": enabled }),
            );
        }
        self.announce(HubEvent::TasksChanged, cx);
    }

    /// Run a task now, whatever its schedule says; that stays as it is.
    pub fn run_task_now(&mut self, id: &str, cx: &mut Cx<Self>) {
        let remote = {
            let mut s = self.sm();
            let remote = s
                .store
                .tasks
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| {
                    t.device
                        .clone()
                        .map(|m| (m.clone(), s.machine_name(&m, t.context.machine_name.as_deref())))
                });
            if remote.is_some()
                && let Some(task) = s.store.tasks.iter_mut().find(|task| task.id == id)
            {
                task.last_status = RunStatus::Running;
            }
            remote
        };
        if let Some((machine, name)) = remote {
            self.announce(HubEvent::TasksChanged, cx);
            Self::call_remote_task(machine, name, "tasks.run", serde_json::json!({ "id": id }));
            return;
        }
        self.start_task_run(id, None, cx);
    }

    fn call_remote_task(machine: String, name: String, method: &'static str, params: serde_json::Value) {
        agl_bridge::runtime().spawn(async move {
            let backend = agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE);
            if let Err(err) = backend.call(method, params).await {
                eprintln!("codeany: remote {method} on {machine}: {err:#}");
            }
            crate::sync::refresh_tasks(machine, name);
        });
    }

    /// Handle `tasks.list|create|update|delete|run` from the CLI, MCP, or another device.
    fn task_command(&mut self, method: &str, params: serde_json::Value, cx: &mut Cx<Self>) -> Result<serde_json::Value, String> {
        let thread_id = params["thread"].as_u64();
        let check_writable = |s: &Shared| -> Result<(), String> {
            if let Some(tid) = thread_id
                && s.thread(tid).is_some_and(|t| t.access == "read_only")
            {
                return Err("this thread is read only".into());
            }
            Ok(())
        };
        match method {
            "tasks.list" => {
                let all = params["all"].as_bool().unwrap_or(false);
                let s = self.s();
                let scope = thread_id.and_then(|tid| {
                    let t = s.thread(tid)?;
                    t.member_of.and_then(|parent| s.thread(parent)).or(Some(t))
                });
                let list: Vec<serde_json::Value> = s
                    .store
                    .tasks
                    .iter()
                    .filter(|task| task.device.is_none() && (all || scope.is_none_or(|t| task.concerns(t))))
                    .map(ScheduledTask::view)
                    .collect();
                Ok(serde_json::Value::Array(list))
            }
            "tasks.create" => {
                let (task, id) = {
                    let s = self.s();
                    check_writable(&s)?;
                    let title = params["title"]
                        .as_str()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .ok_or("title is required")?
                        .to_string();
                    let prompt = params["prompt"]
                        .as_str()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .ok_or("prompt is required")?
                        .to_string();
                    let schedule = parse_schedule_param(&params, None)?;
                    let explicit_target = if params.get("target").is_some_and(|v| !v.is_null()) {
                        Some(serde_json::from_value::<Target>(params["target"].clone()).map_err(|e| format!("invalid target: {e}"))?)
                    } else {
                        None
                    };
                    let (target, owner, context) = resolve_task_binding(&s, thread_id, explicit_target, &params)?;
                    let mut task = ScheduledTask::new(title, prompt, schedule, target, context);
                    task.owner = owner;
                    if let Some(enabled) = params["enabled"].as_bool() {
                        task.enabled = enabled;
                        task.reschedule(chrono::Local::now().timestamp());
                    }
                    if let Some(fresh) = params["fresh"].as_bool() {
                        task.fresh = fresh;
                    }
                    if let Some(missed) = params.get("missed").filter(|v| !v.is_null()) {
                        task.missed = serde_json::from_value(missed.clone()).map_err(|e| format!("invalid missed policy: {e}"))?;
                    }
                    let id = task.id.clone();
                    (task, id)
                };
                self.save_task(task, cx);
                let saved = self
                    .s()
                    .store
                    .tasks
                    .iter()
                    .find(|t| t.id == id)
                    .map(ScheduledTask::view)
                    .ok_or("failed to save scheduled task")?;
                Ok(saved)
            }
            "tasks.update" => {
                let id = params["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .ok_or("id is required")?
                    .to_string();
                let mut task = {
                    let s = self.s();
                    check_writable(&s)?;
                    s.store
                        .tasks
                        .iter()
                        .find(|t| t.id == id && t.device.is_none())
                        .cloned()
                        .ok_or_else(|| format!("scheduled task {id} not found"))?
                };
                if let Some(target) = params.get("target").filter(|v| !v.is_null()) {
                    let target: Target = serde_json::from_value(target.clone())
                        .map_err(|e| format!("invalid target: {e}"))?;
                    task.target = target;
                }
                if let Some(title) = params.get("title").filter(|v| !v.is_null()) {
                    let title = title
                        .as_str()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .ok_or("title cannot be empty")?;
                    task.title = title.to_string();
                }
                if let Some(prompt) = params.get("prompt").filter(|v| !v.is_null()) {
                    let prompt = prompt
                        .as_str()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .ok_or("prompt cannot be empty")?;
                    task.prompt = prompt.to_string();
                }
                let has_schedule_change = ["schedule", "schedule_kind", "kind", "schedule_expr", "expr", "timezone"]
                    .iter()
                    .any(|k| params.get(*k).is_some_and(|v| !v.is_null()));
                if has_schedule_change {
                    let new_schedule = parse_schedule_param(&params, Some(&task.schedule))?;
                    if new_schedule.kind != task.schedule.kind && params.get("missed").is_none_or(serde_json::Value::is_null) {
                        task.missed = tasks::Missed::default_for(&new_schedule);
                    }
                    task.schedule = new_schedule;
                }
                if let Some(enabled) = params["enabled"].as_bool() {
                    task.enabled = enabled;
                }
                if let Some(fresh) = params["fresh"].as_bool() {
                    task.fresh = fresh;
                }
                if let Some(missed) = params.get("missed").filter(|v| !v.is_null()) {
                    task.missed = serde_json::from_value(missed.clone()).map_err(|e| format!("invalid missed policy: {e}"))?;
                }
                self.save_task(task, cx);
                let saved = self
                    .s()
                    .store
                    .tasks
                    .iter()
                    .find(|t| t.id == id)
                    .map(ScheduledTask::view)
                    .ok_or_else(|| format!("scheduled task {id} not found"))?;
                Ok(saved)
            }
            "tasks.delete" => {
                let id = params["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .ok_or("id is required")?
                    .to_string();
                {
                    let s = self.s();
                    check_writable(&s)?;
                    if !s.store.tasks.iter().any(|t| t.id == id && t.device.is_none()) {
                        return Err(format!("scheduled task {id} not found"));
                    }
                }
                self.delete_task(&id, cx);
                Ok(serde_json::json!({ "ok": true, "id": id }))
            }
            "tasks.run" => {
                let id = params["id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .ok_or("id is required")?
                    .to_string();
                {
                    let s = self.s();
                    check_writable(&s)?;
                    let Some(task) = s.store.tasks.iter().find(|t| t.id == id && t.device.is_none()) else {
                        return Err(format!("scheduled task {id} not found"));
                    };
                    if task.last_status == RunStatus::Running {
                        return Err(format!("scheduled task {id} is already running"));
                    }
                }
                self.run_task_now(&id, cx);
                Ok(serde_json::json!({ "ok": true, "id": id }))
            }
            other => Err(format!("unknown task method {other}")),
        }
    }

    /// Start every task whose time has come.
    fn run_due_tasks(&mut self, cx: &mut Cx<Self>) {
        // Hold off starting new scheduled tasks while draining for an upgrade;
        // the incoming service picks them up immediately after restarting.
        if crate::desktop_core::is_draining_for_upgrade() {
            return;
        }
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
            for task in s.store.tasks.iter_mut().filter(|task| task.device.is_none()) {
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
                let chat = if self.s().store.bot(&bot).is_some_and(|b| b.device.is_none()) { self.bot_chat(&bot, cx) } else { None };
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
                    .find(|t| t.machine.is_none() && t.is_group_chat() && t.group.as_ref().and_then(|c| c.group.as_deref()) == Some(group.as_str()))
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

    fn send_task_prompt(&mut self, task: &ScheduledTask, thread: u64, cx: &mut Cx<Self>) {
        // Marked as the task's; a run of a task that starts afresh, in the
        // thread it continues, starts a new session there.
        let fresh = task.fresh && task.target == Target::Thread(thread);
        let message = UserMessage {
            text: task.prompt.clone(),
            task: Some(task.id.clone()),
            fresh,
            at: Some(crate::threads::now_secs()),
            ..Default::default()
        };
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
    fn send_task_to_chat(&mut self, task: &ScheduledTask, chat: u64, cx: &mut Cx<Self>) {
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
    fn apply_incoming(&mut self, incoming: crate::sync::Incoming, cx: &mut Cx<Self>) {
        use crate::sync::Incoming;
        match incoming {
            // An older CodeAny wrote back a thread that runs here.
            Incoming::Put(mut thread) => {
                let id = thread.id;
                let mut s = self.sm();
                // A turn under way here owns the thread until it ends. The
                // writer is shown the record again, not left believing it wrote.
                if thread.is_bot_space() || s.thread(id).is_some_and(Thread::is_bot_space) { return; }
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
                        if thread.created_at == 0 {
                            thread.created_at = existing.effective_created_at();
                        }
                        let grew = thread.items.len() > existing.items.len();
                        *existing = thread;
                        if grew && !shown {
                            s.unread.insert(id);
                        }
                    }
                    None => {
                        if thread.created_at == 0 {
                            thread.created_at = thread.effective_created_at();
                        }
                        s.store.threads.push(thread);
                    }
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
                let mut migrated_routes: Vec<String> = Vec::new();
                // The device says which workspaces are its own: one shown
                // under another id it went by (a direct link, the relay) is
                // the same workspace, reached now as `machine`.
                for ws in s.store.workspaces.iter_mut() {
                    if ws.device.as_deref().is_some_and(|d| d != machine && !crate::ssh::is_ssh(d))
                        && list.iter().any(|r| r.id == ws.id)
                    {
                        if let Some(old) = ws.device.replace(machine.clone())
                            && !migrated_routes.contains(&old)
                        {
                            migrated_routes.push(old);
                        }
                        ws.device_name = Some(name.clone());
                        changed = true;
                    }
                }
                let routes_migrated = !migrated_routes.is_empty();
                let mut tasks_migrated = false;
                for old in &migrated_routes {
                    let (_, moved_tasks) = s.migrate_route(old, &machine, Some(&name));
                    tasks_migrated |= moved_tasks;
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
                    if gone || routes_migrated {
                        // Tell attached windows so workspaces and migrated thread routes refresh together.
                        self.announce(HubEvent::WorkspacesChanged, cx);
                    }
                    if tasks_migrated {
                        self.announce(HubEvent::TasksChanged, cx);
                    }
                    cx.notify();
                }
            }
            Incoming::Bots { machine, bots, groups } => {
                let mut s = self.sm();
                let mut changed = false;
                // Reconcile route changes for bots and groups, mirroring workspaces.
                for bot in s.store.bots.iter_mut() {
                    if bot.device.as_deref().is_some_and(|d| d != machine && !crate::ssh::is_ssh(d))
                        && bots.iter().any(|r| r.id == bot.id)
                    {
                        bot.device = Some(machine.clone());
                        changed = true;
                    }
                }
                for mut theirs in bots.clone() {
                    theirs.device = Some(machine.clone());
                    match s.store.bots.iter_mut().find(|b| b.id == theirs.id) {
                        Some(existing) if existing.device.as_deref() == Some(machine.as_str()) => {
                            if *existing != theirs {
                                *existing = theirs;
                                changed = true;
                            }
                        }
                        Some(_) => {}
                        None => {
                            s.store.bots.push(theirs);
                            changed = true;
                        }
                    }
                }
                let bots_before = s.store.bots.len();
                s.store.bots.retain(|b| {
                    b.device.as_deref() != Some(machine.as_str())
                        || bots.iter().any(|r| r.id == b.id)
                });
                changed |= s.store.bots.len() != bots_before;

                for group in s.store.groups.iter_mut() {
                    if group.device.as_deref().is_some_and(|d| d != machine && !crate::ssh::is_ssh(d))
                        && groups.iter().any(|r| r.id == group.id)
                    {
                        group.device = Some(machine.clone());
                        changed = true;
                    }
                }
                for mut theirs in groups.clone() {
                    theirs.device = Some(machine.clone());
                    match s.store.groups.iter_mut().find(|g| g.id == theirs.id) {
                        Some(existing) if existing.device.as_deref() == Some(machine.as_str()) => {
                            if *existing != theirs {
                                *existing = theirs;
                                changed = true;
                            }
                        }
                        Some(_) => {}
                        None => {
                            s.store.groups.push(theirs);
                            changed = true;
                        }
                    }
                }
                let groups_before = s.store.groups.len();
                s.store.groups.retain(|g| {
                    g.device.as_deref() != Some(machine.as_str())
                        || groups.iter().any(|r| r.id == g.id)
                });
                changed |= s.store.groups.len() != groups_before;

                if changed {
                    drop(s);
                    cx.notify();
                }
            }
            Incoming::Tasks { machine, name, tasks } => {
                let mut s = self.sm();
                let mut changed = false;
                let machine_name = s.machine_name(&machine, Some(&name));
                // Reconcile route changes when a peer moves between direct link and relay.
                for task in s.store.tasks.iter_mut() {
                    if task.device.as_deref().is_some_and(|d| d != machine && !crate::ssh::is_ssh(d))
                        && tasks.iter().any(|r| r.id == task.id)
                    {
                        task.device = Some(machine.clone());
                        task.context.machine = Some(machine.clone());
                        task.context.machine_name = Some(machine_name.clone());
                        changed = true;
                    }
                }
                for mut theirs in tasks.clone() {
                    theirs.device = Some(machine.clone());
                    // Older remote CodeAny builds omit `context` in `tasks.list`;
                    // backfill from the mirrored target thread or bot when available.
                    if theirs.context.agent.is_empty() {
                        match &theirs.target {
                            Target::Thread(tid) => {
                                if let Some(thread) = s
                                    .store
                                    .threads
                                    .iter()
                                    .find(|t| t.id == *tid && t.machine.as_deref() == Some(machine.as_str()))
                                {
                                    theirs.context = tasks::RunContext::of_thread(thread);
                                }
                            }
                            Target::Bot(bid) => {
                                if let Some(bot) = s
                                    .store
                                    .bots
                                    .iter()
                                    .find(|b| b.id == *bid && b.device.as_deref() == Some(machine.as_str()))
                                {
                                    theirs.context = tasks::RunContext {
                                        project: bot.folder.clone(),
                                        workspace: bot.workspace.clone(),
                                        agent: bot.agent.clone(),
                                        access: bot.access.clone(),
                                        model: bot.model.clone(),
                                        effort: bot.effort.clone(),
                                        ..Default::default()
                                    };
                                }
                            }
                            _ => {}
                        }
                    }
                    theirs.context.machine = Some(machine.clone());
                    theirs.context.machine_name = Some(machine_name.clone());
                    match s.store.tasks.iter_mut().find(|t| t.id == theirs.id) {
                        Some(existing) if existing.device.as_deref() == Some(machine.as_str()) => {
                            if *existing != theirs {
                                *existing = theirs;
                                changed = true;
                            }
                        }
                        Some(_) => {}
                        None => {
                            s.store.tasks.push(theirs);
                            changed = true;
                        }
                    }
                }
                let before = s.store.tasks.len();
                s.store.tasks.retain(|t| {
                    t.device.as_deref() != Some(machine.as_str())
                        || tasks.iter().any(|r| r.id == t.id)
                });
                changed |= s.store.tasks.len() != before;
                if changed {
                    drop(s);
                    self.announce(HubEvent::TasksChanged, cx);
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
                let here = self.s().store.threads.iter().any(|t| t.id == id && t.machine.is_none() && t.member_of.is_none());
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
            Incoming::Live(live::Arrived::FetchFailed { machine, id, error }) => self.apply_fetch_failed(machine, id, error, cx),
            Incoming::Live(live::Arrived::Away { machine }) => self.unload_machine(&machine, cx),
            Incoming::MoveToServer { machine } => self.move_to_server(machine, cx),
        }
    }

    fn apply_event(&mut self, id: u64, mut event: AgentEvent, cx: &mut Cx<Self>) {
        let mut s = self.sm();
        if s.paused_for_card.contains(&id) {
            match &mut event {
                AgentEvent::TextDelta { .. }
                | AgentEvent::Reasoning { .. }
                | AgentEvent::ToolStart { .. }
                | AgentEvent::ToolEnd { .. }
                | AgentEvent::Plan { .. }
                | AgentEvent::Error { .. }
                | AgentEvent::PermissionRequest { .. }
                | AgentEvent::QuestionRequest { .. }
                | AgentEvent::Retrying { .. }
                | AgentEvent::Heartbeat { .. } => {
                    // Suppress any in-flight output after an interactive card paused the turn.
                    return;
                }
                AgentEvent::TurnEnded { outcome, error, .. } => {
                    s.paused_for_card.remove(&id);
                    *outcome = "completed".to_string();
                    *error = None;
                }
                _ => {}
            }
        }
        let mut sent = None;
        let mut foreign = None;
        let mut idle = false;
        let mut task_done = None;
        let mut finished_work = None;
        let mut pause_turn = false;
        let finished_tool = match &event {
            AgentEvent::ToolEnd { call_id, ok, .. } => Some((call_id.clone(), *ok)),
            _ => None,
        };
        match &event {
            AgentEvent::Status { status } => {
                // starting, running and waiting (on an approval) are all busy.
                idle = matches!(status.as_str(), "idle" | "suspended" | "closed");
                if idle {
                    if s.running.remove(&id) && !s.is_busy(id) && !s.is_shown(id) {
                        s.unread.insert(id);
                    }
                    if status == "closed" {
                        s.paused_for_card.remove(&id);
                        s.member_turns.remove(&id);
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
                s.paused_for_card.remove(&id);
                s.running.insert(id);
                sent = s.take_pending_prompt(id, turn_id);
                if sent.is_none() {
                    foreign = s.take_foreign_prompt(id, turn_id);
                }
                if (sent.is_some() || foreign.is_some())
                    && let Some(start) = s.thread(id).filter(|t| t.member_of.is_some()).map(|t| t.items.len())
                {
                    s.member_turns.insert(id, (turn_id.clone(), start));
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
                    self.finish_task_run(turn_id, Some(error.clone()), cx);
                    self.member_failed(id, turn_id, error, cx);
                    cx.notify();
                    return;
                }
                if s.thread(id).is_some_and(|t| t.member_of.is_some()) {
                    if !s.member_turns.get(&id).is_some_and(|(active, _)| active == turn_id) {
                        return;
                    }
                    finished_work = s.member_turns.remove(&id).map(|(_, start)| start);
                }
                task_done = Some((turn_id.clone(), error.clone()));
            }
            AgentEvent::Retrying { message } => {
                s.notes.insert(id, tf("Retrying… {message}", &[("message", message.clone())]));
            }
            AgentEvent::Heartbeat { stalled: true, idle_ms, .. } => {
                s.notes.insert(id, tf("No output for {n}s", &[("n", (idle_ms / 1000).to_string())]));
            }
            AgentEvent::TextDelta { .. }
            | AgentEvent::Reasoning { .. }
            | AgentEvent::ToolStart { .. }
            | AgentEvent::ToolEnd { .. } => {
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
                if before > 0 && after == 0 && !s.running.contains(&id) {
                    idle = true;
                }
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
        if let Some((call_id, ok)) = finished_tool
            && let Some(ChatItem::Tool {
                title,
                detail,
                output: Some(output),
                ..
            }) = thread.items.iter().rev().find(|item| {
                matches!(item, ChatItem::Tool { id: tid, .. } if *tid == call_id)
            })
            && crate::turn_cards::tool_requires_user_pause(title, detail.as_deref(), output, ok)
        {
            pause_turn = true;
        }
        let should_stop = pause_turn && s.running.contains(&id);
        if should_stop {
            s.paused_for_card.insert(id);
            s.notes.remove(&id);
            s.store.save();
        } else if sent_message || turn_ended {
            s.store.save();
        }
        if turn_ended {
            s.notes.remove(&id);
        }
        drop(s);
        if should_stop {
            self.stop(id, cx);
        }
        if let Some((turn_id, error)) = task_done {
            self.finish_task_run(&turn_id, error, cx);
        }
        if turn_ended {
            if let Some(start) = finished_work {
                self.bot_turn_ended(id, Some(start));
                self.member_turn_ended(id, start, cx);
            } else if self.s().thread(id).is_some_and(|t| t.member_of.is_none() && t.bot.is_some()) {
                self.bot_turn_ended(id, None);
            }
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
            save_topic_transcript(&s.store, bot, group, group.topics.len() - 1);
        }
        return;
    }
    let name_of = |from: &Option<String>| match from {
        None => "User".to_string(),
        Some(bot) => s.store.bot(bot).map_or_else(|| "(removed bot)".into(), |b| b.handle()),
    };
    let lines: Vec<(String, String)> =
        group.messages.iter().filter(|m| !m.error).map(|m| (name_of(&m.from), m.text.clone())).collect();
    let started = if thread.creation_key.is_some() {
        s.store.group_of(thread).map(|g| g.created_at).or_else(|| group.messages.first().map(|m| m.at)).unwrap_or(thread.updated_at)
    } else {
        thread.id / 1000 // Preserve transcript filenames from timestamp-based ids.
    };
    let text = bots::transcript(&format!("Group chat: {}", thread.title), started, &lines);
    for bot in &group.bots {
        bots::save_transcript(bot, &bots::transcript_name("group-", id, started), &text);
    }
}

fn parse_schedule_param(
    params: &serde_json::Value,
    existing: Option<&tasks::Schedule>,
) -> Result<tasks::Schedule, String> {
    let source = params.get("schedule").filter(|v| v.is_object()).unwrap_or(params);
    let kind = match source.get("schedule_kind").or_else(|| source.get("kind")).and_then(serde_json::Value::as_str) {
        Some("every") => tasks::Kind::Every,
        Some("cron") => tasks::Kind::Cron,
        Some("at") => tasks::Kind::At,
        Some(other) => return Err(format!("invalid schedule kind '{other}' (expected every, cron, or at)")),
        None => existing.map(|s| s.kind).ok_or("schedule kind is required (every, cron, or at)")?,
    };
    let expr = source
        .get("schedule_expr")
        .or_else(|| source.get("expr"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| existing.map(|s| s.expr.as_str()))
        .ok_or("schedule expression is required")?;
    let timezone = source
        .get("timezone")
        .and_then(serde_json::Value::as_str)
        .or_else(|| existing.filter(|s| s.kind == kind && !s.timezone.is_empty()).map(|s| s.timezone.as_str()));
    tasks::Schedule::parse(kind, expr, timezone)
}

fn new_thread_task_context(s: &Shared, thread: Option<&Thread>, params: &serde_json::Value) -> tasks::RunContext {
    let text = |key: &str| params[key].as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_string);
    let default_agent = thread
        .map(|t| t.agent.clone())
        .filter(|a| !a.is_empty())
        .or_else(|| s.store.enabled_agents.first().cloned())
        .unwrap_or_else(|| "claude".into());
    tasks::RunContext {
        machine: None,
        machine_name: None,
        project: text("project").map(std::path::PathBuf::from).or_else(|| thread.and_then(|t| t.project.clone())),
        workspace: text("workspace").or_else(|| thread.and_then(|t| t.workspace.clone())),
        agent: text("agent").unwrap_or(default_agent),
        access: text("access").unwrap_or_else(|| thread.map(|t| t.access.clone()).unwrap_or_else(|| "full".into())),
        model: text("model").or_else(|| thread.and_then(|t| t.model.clone())),
        effort: text("effort").or_else(|| thread.and_then(|t| t.effort.clone())),
        worktree: false,
        reuse_worktree: None,
        start_branch: None,
    }
}

fn resolve_task_binding(
    s: &Shared,
    thread_id: Option<u64>,
    explicit_target: Option<Target>,
    params: &serde_json::Value,
) -> Result<(Target, tasks::Owner, tasks::RunContext), String> {
    let caller_thread = match thread_id {
        Some(id) => Some(s.thread(id).ok_or_else(|| format!("thread {id} not found"))?),
        None => None,
    };
    if let Some(target) = explicit_target {
        let context = match &target {
            Target::Thread(id) => {
                let t = s.thread(*id).ok_or_else(|| format!("thread {id} not found"))?;
                if t.machine.is_some() {
                    return Err("cannot bind a local task to a remote thread".into());
                }
                tasks::RunContext::of_thread(t)
            }
            Target::Bot(bot_id) => {
                let bot = s.store.bot(bot_id).filter(|b| b.device.is_none()).ok_or_else(|| format!("bot {bot_id} not found"))?;
                tasks::RunContext {
                    project: bot.folder.clone(),
                    workspace: bot.workspace.clone(),
                    agent: bot.agent.clone(),
                    access: bot.access.clone(),
                    model: bot.model.clone(),
                    effort: bot.effort.clone(),
                    ..Default::default()
                }
            }
            Target::Group(group_id) => {
                if !s.store.groups.iter().any(|g| g.id == *group_id && g.device.is_none()) {
                    return Err(format!("group {group_id} not found"));
                }
                tasks::RunContext::default()
            }
            Target::NewThread => new_thread_task_context(s, caller_thread, params),
        };
        let owner = match (&target, caller_thread.and_then(|t| t.bot.as_ref())) {
            (Target::Bot(bot_id), Some(caller_bot)) if bot_id == caller_bot => tasks::Owner::Bot(bot_id.clone()),
            _ => tasks::Owner::User,
        };
        return Ok((target, owner, context));
    }
    if let Some(thread) = caller_thread {
        let parent = thread.member_of.and_then(|parent_id| s.thread(parent_id));
        if let Some(parent) = parent {
            if parent.is_bot_chat()
                && let Some(bot_id) = &parent.bot
            {
                let mut ctx = tasks::RunContext::of_thread(thread);
                ctx.machine = None;
                ctx.machine_name = None;
                return Ok((Target::Bot(bot_id.clone()), tasks::Owner::Bot(bot_id.clone()), ctx));
            }
            if parent.is_group_chat()
                && let Some(group_id) = parent.group.as_ref().and_then(|c| c.group.as_ref())
            {
                let mut ctx = tasks::RunContext::of_thread(thread);
                ctx.machine = None;
                ctx.machine_name = None;
                let owner = thread.bot.as_ref().map(|b| tasks::Owner::Bot(b.clone())).unwrap_or(tasks::Owner::User);
                return Ok((Target::Group(group_id.clone()), owner, ctx));
            }
        }
        if thread.is_bot_chat()
            && let Some(bot_id) = &thread.bot
        {
            let mut ctx = tasks::RunContext::of_thread(thread);
            ctx.machine = None;
            ctx.machine_name = None;
            return Ok((Target::Bot(bot_id.clone()), tasks::Owner::Bot(bot_id.clone()), ctx));
        }
        if thread.is_group_chat()
            && let Some(group_id) = thread.group.as_ref().and_then(|c| c.group.as_ref())
        {
            let mut ctx = tasks::RunContext::of_thread(thread);
            ctx.machine = None;
            ctx.machine_name = None;
            return Ok((Target::Group(group_id.clone()), tasks::Owner::User, ctx));
        }
        return Ok((Target::Thread(thread.id), tasks::Owner::User, tasks::RunContext::of_thread(thread)));
    }
    Ok((Target::NewThread, tasks::Owner::User, new_thread_task_context(s, None, params)))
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
    let group_folders: HashMap<String, Option<std::path::PathBuf>> = store
        .groups
        .iter()
        .filter(|g| g.device.is_none())
        .map(|g| (g.id.clone(), g.folder.clone()))
        .collect();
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
        // A group chat's folder is its group's.
        if thread.machine.is_none()
            && thread.is_group_chat()
            && let Some(chat) = &mut thread.group
            && let Some(gid) = &chat.group
            && let Some(folder) = group_folders.get(gid)
            && chat.folder != *folder
        {
            chat.folder = folder.clone();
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
        group.created_at = if thread.creation_key.is_none() { thread.id / 1000 } else {
            chat.messages.first().map_or(thread.updated_at, |m| m.at)
        };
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
    s.is_busy(m) || s.has_running_task(m) || s.pending_prompts.contains_key(&m)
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
fn save_topic_transcript(store: &Store, bot: &str, group: &bots::Chat, ix: usize) {
    let Some(topic) = group.topics.get(ix) else { return };
    let end = group.topics.get(ix + 1).map_or(group.messages.len(), |next| next.from).min(group.messages.len());
    let messages = &group.messages[topic.from.min(end)..end];
    let lines: Vec<(String, String)> = messages
        .iter()
        .filter(|m| !m.error && !m.work_only())
        .map(|m| ((if m.from.is_some() { "You" } else { "User" }).to_string(), m.text.clone()))
        .collect();
    let title = messages.iter().find(|m| m.from.is_none()).map_or_else(String::new, |m| topic_title(&m.text));
    let Some(member) = store.threads.iter().find(|t| t.id == topic.thread) else { return };
    let started = if member.creation_key.is_some() {
        messages.first().map_or(member.updated_at, |m| m.at)
    } else {
        topic.thread / 1000
    };
    bots::save_transcript(bot, &bots::transcript_name("", topic.thread, started), &bots::transcript(&title, started, &lines));
}

/// A topic named by the message that opened it.
fn topic_title(text: &str) -> String {
    text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().chars().take(60).collect()
}

/// The topic of private chat `chat` that its messages from `from` on go
/// to, and the prompt that gives them. Stays on the current topic unless a
/// fresh topic was explicitly requested (e.g. a scheduled task with `fresh`).
fn next_topic(s: &mut Shared, chat: u64, me: &Bot, from: usize) -> (u64, String) {
    let Some(thread) = s.thread(chat) else { return (chat, String::new()) };
    let group = thread.group.clone().unwrap_or_default();
    let workspace = thread.workspace.clone();
    let current = group.topics.last().map(|t| t.thread).filter(|m| s.thread(*m).is_some());
    let keep = current.filter(|m| at_work(s, *m) || !group.new_topic);
    let (member, fresh) = match keep {
        Some(member) => (member, false),
        None => {
            let title = group
                .messages
                .get(from..)
                .and_then(|slice| slice.iter().find(|m| m.from.is_none()))
                .or_else(|| group.messages.get(from))
                .map(|m| topic_title(&m.text))
                .unwrap_or_default();
            let mut topic = bot_thread(me, format!("{} · {title}", me.name));
            topic.agent.clone_from(&thread.agent);
            topic.model.clone_from(&thread.model);
            topic.effort.clone_from(&thread.effort);
            topic.access.clone_from(&thread.access);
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

/// Seed a private bot chat with its opening greeting when nothing has been said yet.
fn ensure_bot_greeting(thread: &mut Thread, bot: &Bot) -> bool {
    let Some(group) = &mut thread.group else { return false };
    if !group.messages.is_empty() {
        return false;
    }
    group.messages.push(GroupMessage::bot(&bot.id, bots::greeting(bot), false));
    true
}

/// Seed any existing empty local private bot chats with their opening greeting.
fn ensure_bot_greetings(store: &mut Store) -> bool {
    let bots: HashMap<String, Bot> = store
        .bots
        .iter()
        .filter(|b| b.device.is_none())
        .map(|b| (b.id.clone(), b.clone()))
        .collect();
    let mut changed = false;
    for thread in &mut store.threads {
        if thread.machine.is_none()
            && thread.is_bot_chat()
            && let Some(bot) = thread.bot.as_deref().and_then(|id| bots.get(id))
        {
            changed |= ensure_bot_greeting(thread, bot);
        }
    }
    changed
}

fn set_bot_model(thread: &mut Thread, agent: &str, model: &Option<String>) {
    if thread.agent == agent && thread.model == *model {
        return;
    }
    let label = |id: &str, model: Option<&str>| {
        let name = crate::threads::agent_name(id);
        model.map_or_else(|| name.clone(), |m| format!("{name} · {m}"))
    };
    let from = label(&thread.agent, thread.model.as_deref());
    thread.switch(agent.to_owned(), model.clone(), from, label(agent, model.as_deref()));
}

/// A model choice (including its effort) and an access choice follow the
/// bot's edited defaults independently until customized in this chat.
fn update_private_chat_defaults(thread: &mut Thread, previous: Option<&Bot>, bot: &Bot) {
    if previous.is_none_or(|old| old.agent == thread.agent && old.model == thread.model && old.effort == thread.effort) {
        set_bot_model(thread, &bot.agent, &bot.model);
        thread.effort.clone_from(&bot.effort);
    }
    if previous.is_none_or(|old| old.access == thread.access) {
        thread.access.clone_from(&bot.access);
    }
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
                save_topic_transcript(store, &bot.id, group, ix);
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
        if let Some(mut reply) = member_reply(items, thread, start..start + turn.len(), bot, true) {
            reply.at = at;
            messages.push(reply);
        }
    }
    messages
}

/// Build the reply from this turn only. A private tool-only turn stays available
/// in the chat, including images saved on its tools.
fn member_reply(transcript: &[ChatItem], member: u64, work: Range<usize>, bot: &str, private: bool) -> Option<GroupMessage> {
    let items = transcript.get(work.clone())?;
    let (reply, error) = turn_answer(items);
    let mut generated_images = Vec::new();
    for item in items {
        if let ChatItem::Tool {
            title,
            status: crate::threads::ToolStatus::Done,
            images,
            ..
        } = item
            && title == "Generate image"
        {
            for path in images {
                if !generated_images.contains(path) {
                    generated_images.push(path.clone());
                }
            }
        }
    }
    let mut message = match (reply, error) {
        (Some(text), _) if !bots::is_pass(&text) => GroupMessage::bot(bot, text, false),
        (None, Some(error)) => GroupMessage::bot(bot, error, true),
        (None, None)
            if !generated_images.is_empty()
                || ((private || crate::turn_cards::has_interactive_card(items))
                    && items.iter().any(|i| matches!(i, ChatItem::Tool { .. } | ChatItem::Plan(_) | ChatItem::Approval { .. }))) =>
        {
            GroupMessage::bot(bot, String::new(), false)
        }
        _ => return None,
    };
    if !message.error && !generated_images.is_empty() {
        message.images = generated_images;
    }
    message.thread = Some(member);
    message.work = Some(work);
    Some(message)
}

/// Older replies have no item range. Match a recorded reply only when both
/// the parent message and its completed member turn are unambiguous.
fn link_historical_bot_work(store: &mut Store) -> bool {
    let mut members: HashMap<u64, Vec<&Thread>> = HashMap::new();
    for thread in &store.threads {
        if let Some(parent) = thread.member_of {
            members.entry(parent).or_default().push(thread);
        }
    }
    let mut found = Vec::new();
    for (chat_ix, chat) in store.threads.iter().enumerate() {
        let Some(group) = &chat.group else { continue };
        let mut wanted = HashMap::new();
        for (ix, reply) in group.messages.iter().enumerate() {
            let Some(bot) = reply.from.as_deref() else { continue };
            // A pre-launch error had no member transcript.
            if reply.work.is_some() || reply.error && reply.thread.is_none() { continue; }
            let key = (bot, reply.thread, reply.at, reply.error, reply.text.as_str());
            wanted.entry(key).and_modify(|row| *row = None).or_insert(Some(ix));
        }
        if wanted.is_empty() { continue; }
        let mut matches = HashMap::new();
        for member in members.get(&chat.id).into_iter().flatten() {
            let Some(bot) = member.bot.as_deref() else { continue };
            let mut offset = 0;
            for segment in member.items.split_inclusive(|i| matches!(i, ChatItem::TurnEnd { .. })) {
                let end = offset + segment.len();
                let base = offset;
                offset = end;
                let Some(ChatItem::TurnEnd { at: Some(at), .. }) = segment.last() else { continue };
                let mut users = segment.iter().enumerate().filter(|(_, i)| matches!(i, ChatItem::User(_)));
                let Some((first, _)) = users.next() else { continue };
                if users.next().is_some() { continue; }
                let (text, error) = match turn_answer(&segment[first..]) {
                    (Some(text), _) => (text, false),
                    (None, Some(error)) => (error, true),
                    _ => continue,
                };
                for thread in [Some(member.id), None] {
                    if let Some(Some(ix)) = wanted.get(&(bot, thread, *at, error, text.as_str())) {
                        matches.entry(*ix).and_modify(|matched| *matched = None)
                            .or_insert(Some((member.id, base + first..end)));
                    }
                }
            }
        }
        found.extend(matches.into_iter().filter_map(|(row, matched)| {
            matched.map(|(member, work)| (chat_ix, row, member, work))
        }));
    }
    let changed = !found.is_empty();
    for (chat, row, member, work) in found {
        if let Some(group) = &mut store.threads[chat].group {
            group.messages[row].thread = Some(member);
            group.messages[row].work = Some(work);
        }
    }
    changed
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

#[derive(Clone, Debug)]
enum DownloadedFastClawAsset {
    Produced {
        file: crate::fastclaw::ProducedFile,
        dest: std::path::PathBuf,
        is_image: bool,
    },
    InlineMarkdown {
        raw_url: String,
        dest: std::path::PathBuf,
    },
}

fn sanitize_fastclaw_filename(raw: &str, fallback_stem: &str, image_ext: Option<&str>) -> String {
    let mut safe: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    if safe.is_empty() || safe == "." || safe == ".." {
        safe = fallback_stem.to_string();
    }
    if let Some(ext) = image_ext
        && !crate::threads::is_image_path(std::path::Path::new(&safe))
    {
        safe.push('.');
        safe.push_str(ext);
    }
    safe
}

async fn download_fastclaw_assets(
    client: &crate::fastclaw::Client,
    thread_id: u64,
    files: &[crate::fastclaw::ProducedFile],
    streamed_text: &str,
) -> Vec<DownloadedFastClawAsset> {
    let mut downloaded = Vec::new();
    let files_dir = crate::paths::thread_dir(thread_id).join("files");
    let mut dir_created = false;
    let mut ensure_dir = || {
        if !dir_created {
            let _ = std::fs::create_dir_all(&files_dir);
            dir_created = true;
        }
    };
    let now = crate::threads::now_secs();
    let mut next_ix = 0usize;
    let mut covered_candidates: Vec<String> = Vec::new();

    for file in files {
        let bytes = if !file.url.trim().is_empty() {
            match client.download_file(&file.url).await {
                Ok(bytes) => Some(bytes),
                Err(_) => file.decode_data_url(),
            }
        } else {
            file.decode_data_url()
        };
        let Some(bytes) = bytes else {
            continue;
        };
        let inferred_ext = file.inferred_image_ext(&bytes);
        let is_image = file.is_image() || inferred_ext.is_some();
        let raw_name = if !file.name.trim().is_empty() {
            file.name.trim()
        } else {
            file.path.trim().rsplit('/').next().unwrap_or("")
        };
        let safe_name = sanitize_fastclaw_filename(
            raw_name,
            if is_image { "image" } else { "file" },
            is_image.then_some(inferred_ext).flatten(),
        );
        ensure_dir();
        let dest = files_dir.join(format!("{now}_{next_ix}_{safe_name}"));
        next_ix += 1;
        if std::fs::write(&dest, &bytes).is_ok() {
            covered_candidates.extend(file.ref_candidates());
            downloaded.push(DownloadedFastClawAsset::Produced {
                file: file.clone(),
                dest,
                is_image,
            });
        }
    }

    // Also materialize inline `data:image/...;base64,...` images and same-origin
    // FastClaw image URLs embedded directly in Markdown that weren't already
    // downloaded via `outcome.files`.
    for raw_url in crate::fastclaw::extract_markdown_image_urls(streamed_text) {
        if covered_candidates.iter().any(|c| c == raw_url.trim()) {
            continue;
        }
        if raw_url.trim().to_ascii_lowercase().starts_with("data:image/") {
            let Some((mime, bytes)) = crate::fastclaw::decode_data_url(&raw_url) else {
                continue;
            };
            let Some(ext) = crate::fastclaw::image_ext_for_mime(&mime)
                .or_else(|| crate::fastclaw::image_ext_from_bytes(&bytes))
            else {
                continue;
            };
            ensure_dir();
            let dest = files_dir.join(format!("{now}_{next_ix}_inline.{ext}"));
            next_ix += 1;
            if std::fs::write(&dest, &bytes).is_ok() {
                covered_candidates.push(raw_url.clone());
                downloaded.push(DownloadedFastClawAsset::InlineMarkdown { raw_url, dest });
            }
        } else if client.is_fastclaw_asset_url(&raw_url) {
            let Ok(bytes) = client.download_file(&raw_url).await else {
                continue;
            };
            let Some(ext) = crate::fastclaw::image_ext_from_bytes(&bytes) else {
                continue;
            };
            ensure_dir();
            let dest = files_dir.join(format!("{now}_{next_ix}_image.{ext}"));
            next_ix += 1;
            if std::fs::write(&dest, &bytes).is_ok() {
                covered_candidates.push(raw_url.clone());
                downloaded.push(DownloadedFastClawAsset::InlineMarkdown { raw_url, dest });
            }
        }
    }

    downloaded
}

fn apply_fastclaw_downloaded_assets(items: &mut Vec<ChatItem>, assets: Vec<DownloadedFastClawAsset>) {
    if assets.is_empty() {
        return;
    }
    let turn_start = items
        .iter()
        .rposition(|item| matches!(item, ChatItem::User(_) | ChatItem::TurnEnd { .. }))
        .map_or(0, |ix| ix + 1);

    let mut produced_images: Vec<std::path::PathBuf> = Vec::new();
    let mut extra_file_links: Vec<String> = Vec::new();

    for asset in assets {
        match asset {
            DownloadedFastClawAsset::Produced { file, dest, is_image } => {
                let candidates = file.ref_candidates();
                let mut replaced = false;
                for item in &mut items[turn_start..] {
                    if let ChatItem::Assistant(text) = item {
                        let (rewritten, did_replace) =
                            crate::fastclaw::rewrite_markdown_file_refs(text, &candidates, &dest);
                        if did_replace {
                            *text = rewritten;
                            replaced = true;
                        }
                    }
                }
                if is_image {
                    if !produced_images.contains(&dest) {
                        produced_images.push(dest);
                    }
                } else if !replaced {
                    let label = if !file.name.trim().is_empty() {
                        file.name.trim().to_string()
                    } else if !file.path.trim().is_empty() {
                        file.path.trim().to_string()
                    } else {
                        dest.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "file".to_string())
                    };
                    extra_file_links.push(format!(
                        "[{label}]({})",
                        crate::fastclaw::format_markdown_dest(&dest)
                    ));
                }
            }
            DownloadedFastClawAsset::InlineMarkdown { raw_url, dest } => {
                for item in &mut items[turn_start..] {
                    if let ChatItem::Assistant(text) = item {
                        let (rewritten, did_replace) =
                            crate::fastclaw::rewrite_markdown_exact_url(text, &raw_url, &dest);
                        if did_replace {
                            *text = rewritten;
                        }
                    }
                }
                if !produced_images.contains(&dest) {
                    produced_images.push(dest);
                }
            }
        }
    }

    if !extra_file_links.is_empty() {
        let suffix = extra_file_links.join("\n");
        match items.last_mut() {
            Some(ChatItem::Assistant(text)) => {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&suffix);
            }
            _ => items.push(ChatItem::Assistant(suffix)),
        }
    }

    if !produced_images.is_empty() {
        let mut insert_at = items.len();
        while insert_at > turn_start && matches!(items[insert_at - 1], ChatItem::Assistant(_)) {
            insert_at -= 1;
        }
        items.insert(
            insert_at,
            ChatItem::Tool {
                id: "fastclaw-files".to_string(),
                title: "Generate image".to_string(),
                detail: None,
                path: None,
                output: None,
                status: crate::threads::ToolStatus::Done,
                code: None,
                images: produced_images,
            },
        );
    }
}

#[cfg(test)]
mod bot_tests {
    // Not `super::*`: gpui's `test` attribute would shadow the standard one.
    use super::{ChatItem, chat_messages, merge_folder, turn_answer};

    #[test]
    fn historical_replies_only_link_to_unambiguous_work_in_their_own_member() {
        use super::{Bot, GroupMessage, Store, bot_chat_thread, bot_thread, link_historical_bot_work};
        let bot = Bot::new("Ada".into(), "A".into(), "codex".into(), "ask".into());
        let mut chat = bot_chat_thread(&bot);
        let mut member = bot_thread(&bot, "topic".into());
        member.member_of = Some(chat.id);
        let mut replies = Vec::new();
        for (at, text, error) in [(1, "same", false), (2, "same", false), (3, "repeat", false), (3, "repeat", false), (4, "failure", true)] {
            member.items.extend([
                ChatItem::User("work".into()),
                if error { ChatItem::Error(text.into()) } else { ChatItem::Assistant(text.into()) },
                ChatItem::TurnEnd { at: Some(at), ms: None, usage: None },
            ]);
            let mut reply = GroupMessage::bot(&bot.id, text.into(), error);
            reply.at = at;
            reply.thread = Some(member.id);
            replies.push(reply);
        }
        let mut before_start = replies.last().unwrap().clone();
        before_start.thread = None;
        replies.push(before_start);
        chat.group.as_mut().unwrap().messages = replies;
        let mut store = Store::default();
        store.threads.extend([chat, member]);
        assert!(link_historical_bot_work(&mut store));
        assert!(!link_historical_bot_work(&mut store));
        let replies = &store.threads[0].group.as_ref().unwrap().messages;
        let ranges: Vec<_> = replies.iter().map(|r| r.work.clone()).collect();
        assert_eq!(ranges, [Some(0..3), Some(3..6), None, None, Some(12..15), None]);
    }

    #[test]
    fn private_tool_only_work_survives_and_is_not_replayed_as_speech() {
        use super::{Bot, Shared, Store, bot_chat_thread, bot_thread, member_reply};
        use crate::{bots, threads::ToolStatus};
        let bot = Bot::new("Ada".into(), "A".into(), "codex".into(), "ask".into());
        let mut chat = bot_chat_thread(&bot);
        let mut member = bot_thread(&bot, "topic".into());
        member.member_of = Some(chat.id);
        let (parent, id) = (chat.id, member.id);
        chat.group.as_mut().unwrap().members.insert(bot.id.clone(), id);
        member.items.extend([
            ChatItem::User("draw".into()),
            ChatItem::Tool { id: "draw".into(), title: "Draw".into(), status: ToolStatus::Done,
                detail: None, path: None, output: None, code: None, images: vec!["result.png".into()] },
            ChatItem::TurnEnd { at: Some(1), ms: None, usage: None },
            ChatItem::User("next".into()),
        ]);
        let result = member_reply(&member.items, id, 0..3, &bot.id, true).unwrap();
        assert!(result.work_only());
        assert!(member_reply(&member.items, id, 0..3, &bot.id, false).is_none());
        let migrated = chat_messages(&member.items[..3], &bot.id, id, 1);
        assert!(migrated[1].work_only());
        assert_eq!(migrated[1].work, Some(0..3));
        let passed = [ChatItem::User("skip".into()), ChatItem::Assistant(bots::PASS.into())];
        assert_eq!(chat_messages(&passed, &bot.id, id, 1).len(), 1);
        let said = bots::GroupMessage::user("continue".into(), vec![]);
        assert_eq!(bots::chat_prompt(&bot, std::slice::from_ref(&result), &[said], true), "continue");

        let mut state = Shared::new(Store::default());
        state.store.threads.extend([chat, member]);
        assert_eq!(state.bot_reply_turn(parent, &result), Some((id, 0..3)));
        assert_eq!(state.bot_reply_turn(parent + 1, &result), None);
        assert_eq!(state.bot_active_turn(parent, &bot.id), None);
        state.member_turns.insert(id, ("next".into(), 3));
        assert_eq!(state.bot_active_turn(parent, &bot.id), Some((id, 3..4)));
    }

    #[test]
    fn private_chat_choices_reach_existing_and_new_topics_without_changing_the_bot() {
        use super::{Bot, Engine, Shared, Store, bot_chat_thread, bot_thread, next_topic};
        use crate::{live, rt};
        use std::{cell::RefCell, rc::Rc};

        let _feed = live::lock_test_feed();
        let bot = Bot::new("Ada".into(), "A".into(), "codex".into(), "ask".into());
        let chat = bot_chat_thread(&bot);
        let id = chat.id;
        let mut group = bot_chat_thread(&bot);
        group.bot = None;
        let mut member = bot_thread(&bot, "A group topic".into());
        member.member_of = Some(group.id);
        let group_member = member.id;
        let mut state = Shared::new(Store::default());
        state.store.bots.push(bot.clone());
        state.store.threads.extend([chat, group, member]);
        let (topic, _) = next_topic(&mut state, id, &bot, 0);
        state.thread_mut(topic).unwrap().items.push(ChatItem::User("previous turn".into()));
        let shared = Rc::new(RefCell::new(state));
        let engine = rt::Model::new(Rc::new(|_| {}), |_| {}, |_| Engine {
            shared: shared.clone(), publishing: false, migrating_servers: Default::default(),
        });
        let mut patch = live::Patch::of(shared.borrow().thread(id).unwrap());
        patch.agent = "claude".into();
        patch.model = Some("sonnet".into());
        patch.effort = Some("high".into());
        patch.access = "read_only".into();
        engine.update(|engine, cx| engine.patch(id, &serde_json::to_value(patch).unwrap(), cx).unwrap());

        let mut s = shared.borrow_mut();
        assert_eq!(s.store.bot(&bot.id).unwrap().access, "ask");
        assert_eq!(s.store.bot(&bot.id).unwrap().agent, "codex");
        assert!(!s.sync_private_topic(group_member));
        s.running.insert(topic);
        s.remote_steer.insert(topic);
        assert!(!s.can_steer(topic), "a queued message must wait for its new access level");
        s.running.remove(&topic);
        assert!(s.sync_private_topic(topic));
        assert!(!s.sync_private_topic(topic));
        assert!(s.thread(topic).unwrap().handoff_context().unwrap().contains("previous turn"));
        s.thread_mut(id).unwrap().group.as_mut().unwrap().new_topic = true;
        let (next, _) = next_topic(&mut s, id, &bot, 0);
        assert_ne!(topic, next);
        for id in [topic, next] {
            let t = s.thread(id).unwrap();
            assert_eq!((t.agent.as_str(), t.model.as_deref(), t.effort.as_deref(), t.access.as_str()),
                ("claude", Some("sonnet"), Some("high"), "read_only"));
        }
    }

    #[test]
    fn edited_bot_defaults_preserve_custom_private_chat_choices() {
        use super::{Bot, bot_chat_thread, update_private_chat_defaults};
        let old = Bot::new("Ada".into(), "A".into(), "codex".into(), "ask".into());
        let mut new = old.clone();
        new.agent = "claude".into();
        new.model = Some("sonnet".into());
        new.effort = Some("high".into());
        new.access = "edit".into();

        let mut chat = bot_chat_thread(&old);
        chat.access = "read_only".into();
        update_private_chat_defaults(&mut chat, Some(&old), &new);
        assert_eq!(chat.access, "read_only");
        assert_eq!((chat.agent, chat.model, chat.effort), (new.agent.clone(), new.model.clone(), new.effort.clone()));

        let mut chat = bot_chat_thread(&old);
        chat.model = Some("private".into());
        update_private_chat_defaults(&mut chat, Some(&old), &new);
        assert_eq!((chat.agent.as_str(), chat.model.as_deref(), chat.effort, chat.access), ("codex", Some("private"), None, new.access));
    }

    #[test]
    fn fastclaw_downloaded_images_rewrite_refs_and_populate_member_reply_images() {
        use super::{
            DownloadedFastClawAsset, apply_fastclaw_downloaded_assets, member_reply,
        };
        let dest = std::path::PathBuf::from("/tmp/.codeany/threads/77/files/1700000000_0_idoubi.png");
        let pdf_dest = std::path::PathBuf::from("/tmp/.codeany/threads/77/files/1700000000_1_report.pdf");
        let mut items = vec![
            ChatItem::User("给 idoubi.ai 截个图".into()),
            ChatItem::Assistant(
                "搞定 👇\n\n![idoubi.ai 截图](idoubi.png)\n\n已存到工作区 `idoubi.png`。".into(),
            ),
        ];
        apply_fastclaw_downloaded_assets(
            &mut items,
            vec![
                DownloadedFastClawAsset::Produced {
                    file: crate::fastclaw::ProducedFile {
                        name: "idoubi.png".into(),
                        path: "idoubi.png".into(),
                        size: 670_000,
                        content_type: "image/png".into(),
                        url: "https://cloud.fastclaw.ai/v1/files/idoubi.png".into(),
                        data_url: String::new(),
                    },
                    dest: dest.clone(),
                    is_image: true,
                },
                DownloadedFastClawAsset::Produced {
                    file: crate::fastclaw::ProducedFile {
                        name: "report.pdf".into(),
                        path: "report.pdf".into(),
                        size: 1200,
                        content_type: "application/pdf".into(),
                        url: "https://cloud.fastclaw.ai/v1/files/report.pdf".into(),
                        data_url: String::new(),
                    },
                    dest: pdf_dest.clone(),
                    is_image: false,
                },
            ],
        );
        let reply = member_reply(&items, 77, 0..items.len(), "fc_bot", true).unwrap();
        assert_eq!(reply.images, vec![dest.clone()]);
        assert!(reply.text.contains("![idoubi.ai 截图](/tmp/.codeany/threads/77/files/1700000000_0_idoubi.png)"));
        assert!(reply.text.contains("`idoubi.png`"));
        assert!(!reply.text.contains("![idoubi.png]("));
        assert!(reply.text.contains("[report.pdf](/tmp/.codeany/threads/77/files/1700000000_1_report.pdf)"));

        // An image-only FastClaw turn (no text) still produces a reply with images.
        let mut image_only = vec![ChatItem::User("draw".into())];
        apply_fastclaw_downloaded_assets(
            &mut image_only,
            vec![DownloadedFastClawAsset::InlineMarkdown {
                raw_url: "data:image/png;base64,AAA=".into(),
                dest: dest.clone(),
            }],
        );
        let reply = member_reply(&image_only, 77, 0..image_only.len(), "fc_bot", false).unwrap();
        assert!(reply.text.is_empty());
        assert_eq!(reply.images, vec![dest]);
    }

    #[test]
    fn a_fresh_queued_prompt_cannot_steer_the_current_session() {
        use super::{PendingPrompt, Shared, Store, UserMessage};
        let mut s = Shared::new(Store::default());
        s.running.insert(7);
        s.remote_steer.insert(7);
        let fresh = PendingPrompt::new(UserMessage { fresh: true, ..Default::default() });
        let fresh_id = fresh.turn_id.clone();
        let queue = s.pending_prompts.entry(7).or_default();
        queue.push_back(fresh);
        queue.push_back(PendingPrompt::new("continue".into()));
        assert!(!s.can_steer(7));
        let pending = s.take_pending_prompt(7, &fresh_id).expect("the fresh prompt is still waiting");
        assert!(!pending.is_submitted());
        assert!(s.can_steer(7));
    }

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
            ChatItem::TurnEnd { ms: None, at: Some(5), usage: None },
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
            ChatItem::TurnEnd { ms: None, at: None, usage: None },
        ];
        assert_eq!(turn_answer(&items), (Some("Found it\n\ntwice".into()), None));
        let items = vec![ChatItem::User("q".into()), ChatItem::Assistant("thinking aloud".into()), tool];
        assert_eq!(turn_answer(&items).0.as_deref(), Some("thinking aloud"));
        let items = vec![ChatItem::User("q".into()), ChatItem::Error("no credit".into())];
        assert_eq!(turn_answer(&items), (None, Some("no credit".into())));
    }

    #[test]
    fn remote_lru_evicts_oldest_idle_transcripts_and_keeps_metadata() {
        use super::{Shared, estimate_items_bytes};
        use crate::threads::{Store, Thread};
        let mut store = Store::default();
        let make = |id: u64, payload: &str| {
            let mut t = Thread::new(None, "codex".into(), "full".into());
            t.id = id;
            t.machine = Some("mini".into());
            t.items = vec![ChatItem::Assistant(payload.into())];
            t
        };
        store.threads.push(make(1, &"a".repeat(200)));
        store.threads.push(make(2, &"b".repeat(200)));
        store.threads.push(make(3, &"c".repeat(200)));
        store.threads.push(make(4, &"d".repeat(200)));

        let mut shared = Shared::new(store);
        for id in [1u64, 2, 3, 4] {
            let bytes = estimate_items_bytes(&shared.thread(id).unwrap().items);
            shared.touch_remote_lru(id, bytes);
        }
        // Protect oldest thread (1) as running, and thread (2) as last requested.
        shared.running.insert(1);
        shared.last_requested_remote = Some(2);

        let evicted = shared.evict_remote_transcripts(3, usize::MAX);
        assert_eq!(evicted, vec![3]);
        // Metadata stays in store.threads, items cleared, unloaded_remote recorded.
        let t3 = shared.thread(3).expect("metadata must remain");
        assert!(t3.items.is_empty());
        assert_eq!(shared.unloaded_remote.get(&3).map(|r| r.len), Some(1));
        assert!(!shared.thread(1).unwrap().items.is_empty());
        assert!(!shared.thread(2).unwrap().items.is_empty());
        assert!(!shared.thread(4).unwrap().items.is_empty());

        // Byte budget evicts thread 4 next, leaving protected 1 and 2 intact.
        let evicted = shared.evict_remote_transcripts(20, 400);
        assert_eq!(evicted, vec![4]);
        assert!(shared.is_remote_unloaded(4));
        assert!(!shared.thread(1).unwrap().items.is_empty());
        assert!(!shared.thread(2).unwrap().items.is_empty());
    }

    #[test]
    fn remote_reset_metadata_stays_in_memory_until_loaded_and_cleans_up_when_gone() {
        use super::{Engine, Shared};
        use crate::{live, rt, threads::{Store, Thread}};
        use std::{cell::RefCell, collections::HashSet, rc::Rc};
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let mut store = Store::default();
            store.ensure_workspaces("mbp");
            let spawner: rt::Spawner = Rc::new(|fut| {
                tokio::task::spawn_local(fut);
            });
            let engine = rt::Model::new(spawner, |_| {}, |_| Engine {
                shared: Rc::new(RefCell::new(Shared::new(store))),
                publishing: false,
                migrating_servers: HashSet::new(),
            });

            let mut remote = Thread::new(None, "codex".into(), "full".into());
            remote.id = 88_001;
            remote.title = "remote history".into();
            let items = vec![
                ChatItem::User("hello".into()),
                ChatItem::Assistant("world".into()),
            ];
            let hash = crate::sync::content_hash(&items);

            // 1. Metadata-only reset update (`from = 2`, `items = []`) keeps thread in memory without marking unread.
            engine.update(|e, cx| {
                e.apply_update(
                    "mini".into(),
                    live::Update {
                        id: remote.id,
                        deleted: false,
                        meta: Some(remote.meta_clone()),
                        from: 2,
                        items: Vec::new(),
                        len: 2,
                        content: hash,
                        live: live::Live::default(),
                        more: false,
                    },
                    cx,
                );
            });
            engine.update(|e, _| {
                let s = e.s();
                let t = s.thread(remote.id).expect("metadata must be kept in memory");
                assert_eq!(t.title, "remote history");
                assert!(t.items.is_empty());
                assert!(s.is_remote_unloaded(remote.id));
                assert!(!s.loading_remote.contains(&remote.id));
                assert!(!s.unread.contains(&remote.id));
            });

            // 2. Full fetched transcript populates items without marking existing history unread.
            engine.update(|e, cx| {
                e.apply_update(
                    "mini".into(),
                    live::Update {
                        id: remote.id,
                        deleted: false,
                        meta: Some(remote.meta_clone()),
                        from: 0,
                        items: items.clone(),
                        len: 2,
                        content: hash,
                        live: live::Live::default(),
                        more: false,
                    },
                    cx,
                );
            });
            engine.update(|e, _| {
                let s = e.s();
                let t = s.thread(remote.id).unwrap();
                assert_eq!(t.items.len(), 2);
                assert!(!s.is_remote_unloaded(remote.id));
                assert!(!s.unread.contains(&remote.id));
                assert!(s.remote_lru.contains_key(&remote.id));
            });

            // 3. Another unloaded thread deleted on owner is removed by apply_listed.
            let mut gone = Thread::new(None, "codex".into(), "full".into());
            gone.id = 88_002;
            engine.update(|e, cx| {
                e.apply_update(
                    "mini".into(),
                    live::Update {
                        id: gone.id,
                        deleted: false,
                        meta: Some(gone.meta_clone()),
                        from: 1,
                        items: Vec::new(),
                        len: 1,
                        content: 42,
                        live: live::Live::default(),
                        more: false,
                    },
                    cx,
                );
                e.apply_listed(
                    "mini".into(),
                    vec![live::Listed { id: remote.id, len: 2, content: hash }],
                    cx,
                );
            });
            engine.update(|e, _| {
                let s = e.s();
                assert!(s.thread(remote.id).is_some());
                assert!(s.thread(gone.id).is_none());
                assert!(!s.is_remote_unloaded(gone.id));
            });
        });
    }

    #[test]
    fn is_visible_thread_matches_cross_device_visibility() {
        use super::{PendingPrompt, PromptState, RemoteTranscript, Shared};
        use crate::threads::{Store, Thread, UserMessage};
        use std::collections::VecDeque;

        let mut shared = Shared::new(Store::default());
        let mut empty = Thread::new(None, "antigravity".into(), "full".into());
        empty.id = 91_001;
        empty.title = "failed first turn".into();
        assert!(!shared.is_visible_thread(&empty));

        // Visible while a first prompt is queued or failed (retryable).
        shared.pending_prompts.insert(
            empty.id,
            VecDeque::from([PendingPrompt {
                turn_id: "t1".into(),
                message: UserMessage::from("hello"),
                state: PromptState::Failed("boom".into()),
            }]),
        );
        assert!(shared.is_visible_thread(&empty));
        shared.pending_prompts.remove(&empty.id);
        assert!(!shared.is_visible_thread(&empty));

        // Visible while running or when remote transcript is unloaded.
        shared.running.insert(empty.id);
        assert!(shared.is_visible_thread(&empty));
        shared.running.remove(&empty.id);

        shared.unloaded_remote.insert(empty.id, RemoteTranscript { len: 3, content: 99 });
        assert!(shared.is_visible_thread(&empty));
        shared.unloaded_remote.remove(&empty.id);

        // Bot chats stay visible even before messages.
        let mut bot = Thread::new(None, "claude".into(), "full".into());
        bot.id = 91_002;
        bot.bot = Some("bot_1".into());
        assert!(shared.is_visible_thread(&bot));
    }

    #[test]
    fn remote_bots_and_chats_mirror_and_unload_cleanly() {
        let _turn = crate::live::lock_test_feed();
        use super::{Bot, Engine, GroupMessage, Shared, bot_chat_thread, bot_thread};
        use crate::{
            live, rt, sync::Incoming,
            threads::{Store, Workspace},
        };
        use std::{cell::RefCell, collections::HashSet, rc::Rc};

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let mut store = Store::default();
            store.ensure_workspaces("mbp");
            let local_bot = Bot::new("Here".into(), "🤖".into(), "claude".into(), "edit".into());
            store.bots.push(local_bot.clone());
            let remote_ws = Workspace::new("Mini".into(), None, Some("mini".into()), Some("Mini".into()));
            store.workspaces.push(remote_ws.clone());

            let spawner: rt::Spawner = Rc::new(|fut| {
                tokio::task::spawn_local(fut);
            });
            let engine = rt::Model::new(spawner, |_| {}, |_| Engine {
                shared: Rc::new(RefCell::new(Shared::new(store))),
                publishing: false,
                migrating_servers: HashSet::new(),
            });

            // 1. Remote bots arrive via Incoming::Bots and map to the remote workspace.
            let mut remote_bot = Bot::new("Ada".into(), "🦊".into(), "codex".into(), "edit".into());
            remote_bot.workspace = Some(remote_ws.id.clone());
            engine.update(|e, cx| {
                e.apply_incoming(
                    Incoming::Bots { machine: "mini".into(), bots: vec![remote_bot.clone()], groups: Vec::new() },
                    cx,
                );
            });
            engine.update(|e, _| {
                let s = e.s();
                let mirrored = s.store.bot(&remote_bot.id).expect("remote bot mirrored");
                assert_eq!(mirrored.device.as_deref(), Some("mini"));
                assert_eq!(s.store.bot_workspace(mirrored).map(|w| w.id.as_str()), Some(remote_ws.id.as_str()));
            });

            // 2. Remote bot private chat and its active member thread mirror live with member_turn.
            let mut chat = bot_chat_thread(&remote_bot);
            chat.workspace = Some(remote_ws.id.clone());
            let mut member = bot_thread(&remote_bot, "topic".into());
            member.member_of = Some(chat.id);
            member.items = vec![
                ChatItem::User("inspect".into()),
                ChatItem::Tool {
                    id: "c1".into(),
                    title: "Read".into(),
                    detail: Some("src/main.rs".into()),
                    path: None,
                    code: None,
                    status: crate::threads::ToolStatus::Running,
                    output: None,
                    images: Vec::new(),
                },
            ];
            let member_hash = crate::sync::content_hash(&member.items);
            chat.group.as_mut().unwrap().members.insert(remote_bot.id.clone(), member.id);
            chat.group.as_mut().unwrap().messages.push(GroupMessage::user("inspect".into(), Vec::new()));

            engine.update(|e, cx| {
                e.apply_update(
                    "mini".into(),
                    live::Update {
                        id: chat.id,
                        deleted: false,
                        meta: Some(chat.meta_clone()),
                        from: 0,
                        items: Vec::new(),
                        len: 0,
                        content: 0,
                        live: live::Live::default(),
                        more: false,
                    },
                    cx,
                );
                e.apply_update(
                    "mini".into(),
                    live::Update {
                        id: member.id,
                        deleted: false,
                        meta: Some(member.meta_clone()),
                        from: 0,
                        items: member.items.clone(),
                        len: member.items.len(),
                        content: member_hash,
                        live: live::Live {
                            running: true,
                            member_turn: Some(("turn_1".into(), 0)),
                            ..Default::default()
                        },
                        more: false,
                    },
                    cx,
                );
            });
            engine.update(|e, _| {
                let s = e.s();
                assert_eq!(s.group_busy(chat.id), vec![remote_bot.id.clone()]);
                assert_eq!(s.bot_active_turn(chat.id, &remote_bot.id), Some((member.id, 0..2)));
                // Hidden member threads never mark themselves unread.
                assert!(!s.unread.contains(&member.id));
            });

            // 3. When the remote bot posts a reply while nobody views the chat, the chat becomes unread.
            chat.group.as_mut().unwrap().messages.push(GroupMessage::bot(&remote_bot.id, "done".into(), false));
            engine.update(|e, cx| {
                e.apply_update(
                    "mini".into(),
                    live::Update {
                        id: chat.id,
                        deleted: false,
                        meta: Some(chat.meta_clone()),
                        from: 0,
                        items: Vec::new(),
                        len: 0,
                        content: 0,
                        live: live::Live::default(),
                        more: false,
                    },
                    cx,
                );
            });
            engine.update(|e, _| {
                assert!(e.s().unread.contains(&chat.id));
            });

            // 4. Disconnecting unloads remote bots, threads, and member_turns, keeping local bots intact.
            engine.update(|e, cx| e.unload_machine("mini", cx));
            engine.update(|e, _| {
                let s = e.s();
                assert!(s.store.bot(&local_bot.id).is_some());
                assert!(s.store.bot(&remote_bot.id).is_none());
                assert!(s.thread(chat.id).is_none());
                assert!(s.thread(member.id).is_none());
                assert!(!s.member_turns.contains_key(&member.id));
            });

            // 5. Remote RPC commands create, edit, open chat, and delete bots on their owning device.
            let local_ws_id = engine.update(|e, _| e.s().store.workspaces.iter().find(|w| w.device.is_none()).unwrap().id.clone());
            let created_id: String = engine.update(|e, cx| {
                let reply = e
                    .command(
                        "bots.create",
                        serde_json::json!({
                            "profile": { "name": "Ops", "avatar": "🛠️", "description": "Helper" },
                            "preferred_agent": null,
                            "access": "edit",
                            "workspace": local_ws_id,
                        }),
                        cx,
                    )
                    .unwrap();
                let bot: Bot = serde_json::from_value(reply["bot"].clone()).unwrap();
                assert_eq!(bot.name, "Ops");
                assert_eq!(bot.device, None);
                bot.id
            });
            engine.update(|e, cx| {
                let edited = e
                    .command(
                        "bots.edit_profile",
                        serde_json::json!({
                            "id": created_id,
                            "profile": { "name": "Ops2", "avatar": "🚀", "description": "Updated" },
                        }),
                        cx,
                    )
                    .unwrap();
                let bot: Bot = serde_json::from_value(edited["bot"].clone()).unwrap();
                assert_eq!(bot.name, "Ops2");

                let chat = e
                    .command("bots.chat", serde_json::json!({ "id": created_id }), cx)
                    .unwrap();
                let chat_id = chat["id"].as_u64().unwrap();
                assert!(e.s().thread(chat_id).is_some_and(|t| {
                    t.is_bot_chat()
                        && t.group.as_ref().is_some_and(|g| {
                            g.messages.len() == 1
                                && g.messages[0].from.as_deref() == Some(created_id.as_str())
                                && g.messages[0].text.contains("Ops2")
                                && g.messages[0].text.contains("Updated")
                        })
                }));
                // Opening again does not duplicate the greeting.
                let again = e
                    .command("bots.chat", serde_json::json!({ "id": created_id }), cx)
                    .unwrap();
                assert_eq!(again["id"].as_u64().unwrap(), chat_id);
                assert_eq!(e.s().thread(chat_id).unwrap().group.as_ref().unwrap().messages.len(), 1);

                e.command("bots.delete", serde_json::json!({ "id": created_id }), cx).unwrap();
                assert!(e.s().store.bot(&created_id).is_none());
                assert!(e.s().thread(chat_id).is_none());
            });
        });
    }

    #[test]
    fn private_bot_greeting_seeds_empty_chats_and_keeps_first_topic_clean() {
        use super::{Bot, GroupMessage, Shared, Store, bot_chat_thread, ensure_bot_greetings, next_topic};

        let mut bot = Bot::new("喝水提醒".into(), "🐝".into(), "claude".into(), "edit".into());
        bot.description = "提醒喝水".into();
        let chat = bot_chat_thread(&bot);
        let chat_id = chat.id;
        let mut store = Store::default();
        store.bots.push(bot.clone());
        store.threads.push(chat);

        assert!(ensure_bot_greetings(&mut store));
        assert!(!ensure_bot_greetings(&mut store));
        {
            let messages = &store.threads[0].group.as_ref().unwrap().messages;
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].from.as_deref(), Some(bot.id.as_str()));
            assert!(messages[0].text.contains("喝水提醒"));
            assert!(messages[0].text.contains("提醒喝水"));
        }

        store.threads[0]
            .group
            .as_mut()
            .unwrap()
            .messages
            .push(GroupMessage::user("每小时提醒我喝水".into(), Vec::new()));
        let mut state = Shared::new(store);
        let (topic_id, prompt) = next_topic(&mut state, chat_id, &bot, 0);
        assert_eq!(prompt, "每小时提醒我喝水");
        assert_eq!(state.thread(topic_id).unwrap().title, "喝水提醒 · 每小时提醒我喝水");
        assert_eq!(state.thread(chat_id).unwrap().group.as_ref().unwrap().topics[0].from, 0);
    }

    #[test]
    fn task_commands_crud_and_bind_to_bot_topic_thread() {
        let _turn = crate::live::lock_test_feed();
        use super::{Bot, Engine, Shared, Store, bot_chat_thread, next_topic};
        use crate::rt;
        use crate::tasks::{Owner, Target};
        use std::{cell::RefCell, collections::HashSet, rc::Rc};

        let mut bot = Bot::new("喝水提醒".into(), "🐝".into(), "claude".into(), "edit".into());
        bot.description = "提醒喝水".into();
        let chat = bot_chat_thread(&bot);
        let chat_id = chat.id;
        let mut ro_thread = crate::threads::Thread::new(None, "claude".into(), "read_only".into());
        ro_thread.id = chat_id + 100;
        let ro_id = ro_thread.id;

        let mut store = Store::default();
        store.bots.push(bot.clone());
        store.threads.push(chat);
        store.threads.push(ro_thread);

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let spawner: rt::Spawner = Rc::new(|fut| {
                tokio::task::spawn_local(fut);
            });
            let engine = rt::Model::new(spawner, |_| {}, |_| Engine {
                shared: Rc::new(RefCell::new(Shared::new(store))),
                publishing: false,
                migrating_servers: HashSet::new(),
            });
            let topic_id = engine.update(|e, _| {
                let mut s = e.sm();
                next_topic(&mut s, chat_id, &bot, 0).0
            });

            let created = engine.update(|e, cx| {
                e.command(
                    "tasks.create",
                    serde_json::json!({
                        "thread": topic_id,
                        "title": "喝水提醒",
                        "prompt": "提醒用户喝水",
                        "schedule_kind": "every",
                        "schedule_expr": "5m",
                    }),
                    cx,
                )
                .unwrap()
            });
            let task_id = created["id"].as_str().unwrap().to_string();
            assert_eq!(created["title"], "喝水提醒");
            assert_eq!(created["enabled"], true);
            assert_eq!(created["fresh"], true);
            assert!(created["next_run_at"].as_i64().is_some());
            assert_eq!(
                serde_json::from_value::<Target>(created["target"].clone()).unwrap(),
                Target::Bot(bot.id.clone())
            );
            assert_eq!(
                serde_json::from_value::<Owner>(created["owner"].clone()).unwrap(),
                Owner::Bot(bot.id.clone())
            );

            // Scoped list from the bot's topic thread returns this task; another thread's scoped list does not.
            engine.update(|e, cx| {
                let bot_tasks = e
                    .command("tasks.list", serde_json::json!({ "thread": topic_id }), cx)
                    .unwrap();
                assert_eq!(bot_tasks.as_array().unwrap().len(), 1);
                let ro_tasks = e
                    .command("tasks.list", serde_json::json!({ "thread": ro_id }), cx)
                    .unwrap();
                assert_eq!(ro_tasks.as_array().unwrap().len(), 0);
                let all_tasks = e
                    .command("tasks.list", serde_json::json!({ "thread": ro_id, "all": true }), cx)
                    .unwrap();
                assert_eq!(all_tasks.as_array().unwrap().len(), 1);

                // Read-only thread cannot mutate tasks.
                let denied = e.command(
                    "tasks.create",
                    serde_json::json!({
                        "thread": ro_id,
                        "title": "blocked",
                        "prompt": "nope",
                        "schedule_kind": "every",
                        "schedule_expr": "10m",
                    }),
                    cx,
                );
                assert!(denied.is_err());

                // Update schedule, fresh, and pause.
                let updated = e
                    .command(
                        "tasks.update",
                        serde_json::json!({
                            "thread": topic_id,
                            "id": task_id,
                            "schedule_expr": "15m",
                            "enabled": false,
                            "fresh": false,
                        }),
                        cx,
                    )
                    .unwrap();
                assert_eq!(updated["schedule"]["expr"], "15m");
                assert_eq!(updated["enabled"], false);
                assert_eq!(updated["fresh"], false);
                assert!(updated["next_run_at"].is_null());

                // Delete.
                e.command("tasks.delete", serde_json::json!({ "thread": topic_id, "id": task_id }), cx)
                    .unwrap();
                let after = e
                    .command("tasks.list", serde_json::json!({ "all": true }), cx)
                    .unwrap();
                assert!(after.as_array().unwrap().is_empty());
            });
        });
    }

    #[test]
    fn remote_tasks_mirror_for_overview_and_settings_without_reexporting() {
        use std::cell::RefCell;
        use std::collections::HashSet;
        use std::path::PathBuf;
        use std::rc::Rc;
        use super::{Engine, Shared};
        use crate::rt;
        use crate::sync::Incoming;
        use crate::tasks::{self, ScheduledTask, Target};
        use crate::threads::{Store, Thread};

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let mut store = Store::default();
            let mut remote_thread = Thread::new(None, "antigravity".into(), "full".into());
            remote_thread.id = 4242;
            remote_thread.machine = Some("mini".into());
            remote_thread.machine_name = Some("mini".into());
            remote_thread.project = Some(PathBuf::from("/Users/mini/work"));
            store.threads.push(remote_thread.clone());

            let spawner: rt::Spawner = Rc::new(|fut| {
                tokio::task::spawn_local(fut);
            });
            let engine = rt::Model::new(spawner, |_| {}, |_| Engine {
                shared: Rc::new(RefCell::new(Shared::new(store))),
                publishing: false,
                migrating_servers: HashSet::new(),
            });

            // Simulate a legacy remote `tasks.list` payload without `context`.
            let mut remote_task = ScheduledTask::new(
                "Joke every 5m".into(),
                "Tell a joke".into(),
                tasks::Schedule::every(300),
                Target::Thread(4242),
                tasks::RunContext::default(),
            );
            remote_task.id = "task_mini_1".into();

            engine.update(|e, cx| {
                e.apply_incoming(
                    Incoming::Tasks {
                        machine: "mini".into(),
                        name: "mini".into(),
                        tasks: vec![remote_task.clone()],
                    },
                    cx,
                );
            });

            // 1. Mirrored task is present, tagged with `mini`, backfilled from the remote thread,
            //    and concerns the remote thread (so thread overview & Settings → mini both show it).
            engine.update(|e, cx| {
                {
                    let s = e.s();
                    assert_eq!(s.store.tasks.len(), 1);
                    let mirrored = &s.store.tasks[0];
                    assert_eq!(mirrored.device.as_deref(), Some("mini"));
                    assert_eq!(mirrored.context.machine.as_deref(), Some("mini"));
                    assert_eq!(mirrored.context.agent, "antigravity");
                    assert_eq!(mirrored.context.project.as_deref(), Some(std::path::Path::new("/Users/mini/work")));
                    assert!(mirrored.concerns(&remote_thread));
                }

                // 2. Local `tasks.list` never re-exports mirrored remote tasks (no ping-pong loop).
                let local_list = e
                    .command("tasks.list", serde_json::json!({ "all": true }), cx)
                    .unwrap();
                assert!(local_list.as_array().unwrap().is_empty());

                // 3. Disconnecting `mini` drops its mirrored tasks cleanly.
                e.unload_machine("mini", cx);
                assert!(e.s().store.tasks.is_empty());
            });
        });
    }

    #[test]
    fn shared_is_idle_tracks_only_local_work() {
        use super::{BackgroundTask, Shared, Store, Thread};
        let mut store = Store::default();
        let local = Thread::new(None, "codex".into(), "ask".into());
        let local_id = local.id;
        let mut remote = Thread::new(None, "codex".into(), "ask".into());
        remote.machine = Some("mini".into());
        let remote_id = remote.id;
        store.threads.push(local);
        store.threads.push(remote);

        let mut s = Shared::new(store);
        assert!(s.is_idle());

        // Remote running thread does not block local idle.
        s.running.insert(remote_id);
        assert!(s.is_idle());

        // Local running thread blocks idle.
        s.running.insert(local_id);
        assert!(!s.is_idle());
        s.running.remove(&local_id);
        assert!(s.is_idle());

        // Local running background task blocks idle; ended one does not.
        let bg: BackgroundTask = serde_json::from_value(serde_json::json!({
            "id": "bg1",
            "kind": "shell",
            "label": "build",
            "status": "running",
        }))
        .unwrap();
        s.tasks.insert(local_id, vec![bg]);
        assert!(!s.is_idle());
        s.tasks.get_mut(&local_id).unwrap()[0].status = "completed".into();
        s.tasks.get_mut(&local_id).unwrap()[0].ended_at = Some(2);
        assert!(s.is_idle());
    }

    #[test]
    fn group_folder_binding_updates_workspace_and_retires_member_sessions() {
        use std::{cell::RefCell, collections::HashSet, path::PathBuf, rc::Rc};
        use super::{Engine, Shared, Store, Thread, bots, rt};

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async {
            let root = std::env::temp_dir().join(format!("codeany-group-folder-test-{}", std::process::id()));
            let proj_a = root.join("project-a");
            let proj_b = root.join("project-b");
            let _ = std::fs::create_dir_all(&proj_a);
            let _ = std::fs::create_dir_all(&proj_b);

            let bot_a = bots::Bot::new("Alpha".into(), "🦊".into(), "codex".into(), "edit".into());
            let bot_b = bots::Bot::new("Beta".into(), "🦉".into(), "claude".into(), "edit".into());
            let mut store = Store::default();
            store.bots.push(bot_a.clone());
            store.bots.push(bot_b.clone());

            let spawner: rt::Spawner = Rc::new(|fut| {
                tokio::task::spawn_local(fut);
            });
            let engine = rt::Model::new(spawner, |_| {}, |_| Engine {
                shared: Rc::new(RefCell::new(Shared::new(store))),
                publishing: false,
                migrating_servers: HashSet::new(),
            });

            let mut group = bots::Group::new(
                "Project Squad".into(),
                vec![bot_a.id.clone(), bot_b.id.clone()],
                Some(proj_a.clone()),
            );

            let chat_id = engine.update(|e, cx| e.save_group(group.clone(), None, cx));

            // 1. Bound folder is stored on both Group and Chat and used by member threads.
            let (idle_member_id, busy_member_id) = engine.update(|e, _| {
                let mut s = e.sm();
                let chat = s.thread(chat_id).unwrap();
                assert_eq!(chat.chat_workspace().as_deref(), Some(proj_a.as_path()));
                assert_eq!(s.store.group(&group.id).and_then(|g| g.folder.as_deref()), Some(proj_a.as_path()));

                let mut idle_member = Thread::new(None, "codex".into(), "edit".into());
                idle_member.bot = Some(bot_a.id.clone());
                idle_member.member_of = Some(chat_id);
                let idle_id = idle_member.id;

                let mut busy_member = Thread::new(None, "claude".into(), "edit".into());
                busy_member.bot = Some(bot_b.id.clone());
                busy_member.member_of = Some(chat_id);
                let busy_id = busy_member.id;

                assert_eq!(idle_member.cwd(Some(chat)).as_deref(), Some(proj_a.as_path()));
                s.store.threads.push(idle_member);
                s.store.threads.push(busy_member);
                let members = &mut s.thread_mut(chat_id).unwrap().group.as_mut().unwrap().members;
                members.insert(bot_a.id.clone(), idle_id);
                members.insert(bot_b.id.clone(), busy_id);
                s.running.insert(busy_id);
                (idle_id, busy_id)
            });

            // 2. Switching to project-b retires the idle member mapping (keeping its historical thread)
            //    and marks the busy member stale so it retires once its in-flight turn completes.
            group.folder = Some(proj_b.clone());
            engine.update(|e, cx| e.save_group(group.clone(), None, cx));
            engine.update(|e, _| {
                let s = e.s();
                let chat = s.thread(chat_id).unwrap();
                assert_eq!(chat.chat_workspace().as_deref(), Some(proj_b.as_path()));
                let members = &chat.group.as_ref().unwrap().members;
                assert!(!members.contains_key(&bot_a.id));
                assert_eq!(members.get(&bot_b.id), Some(&busy_member_id));
                assert!(s.thread(idle_member_id).is_some());
                assert!(s.stale_members.contains(&busy_member_id));
                let mut probe = Thread::new(None, "codex".into(), "edit".into());
                probe.bot = Some(bot_a.id.clone());
                probe.member_of = Some(chat_id);
                assert_eq!(probe.cwd(Some(chat)).as_deref(), Some(proj_b.as_path()));
            });

            // 3. Clearing folder reverts back to the group's own workspace directory.
            group.folder = None;
            engine.update(|e, cx| e.save_group(group.clone(), None, cx));
            engine.update(|e, _| {
                let s = e.s();
                let chat = s.thread(chat_id).unwrap();
                assert_eq!(
                    chat.chat_workspace(),
                    Some(crate::paths::group_dir(&group.id).join("workspace"))
                );
                assert_eq!(s.store.group(&group.id).and_then(|g| g.folder.as_ref()), None::<&PathBuf>);
            });

            let _ = std::fs::remove_dir_all(&root);
        });
    }

    #[test]
    fn tidy_bot_folders_syncs_group_chat_folder_with_group() {
        use std::path::PathBuf;
        use super::{Store, Thread, bots, tidy_bot_folders};

        let target = PathBuf::from("/tmp/codeany-synced-group-folder");
        let group = bots::Group::new("Sync Team".into(), vec!["bot_a".into(), "bot_b".into()], Some(target.clone()));
        let mut chat = Thread::new(None, String::new(), "ask".into());
        chat.group = Some(bots::Chat {
            group: Some(group.id.clone()),
            bots: group.bots.clone(),
            folder: None,
            ..Default::default()
        });
        let chat_id = chat.id;
        let mut store = Store::default();
        store.groups.push(group.clone());
        store.threads.push(chat);

        assert!(tidy_bot_folders(&mut store));
        let updated = store.threads.iter().find(|t| t.id == chat_id).unwrap();
        assert_eq!(updated.chat_workspace(), Some(target));

        let _ = std::fs::remove_dir_all(crate::paths::group_dir(&group.id));
    }

    #[test]
    fn auto_archive_sweep_respects_all_guards_and_unarchives_on_enqueue() {
        use std::{cell::RefCell, collections::HashSet, rc::Rc};
        use super::{ChatItem, Engine, Shared, Store, Target, Thread, UserMessage, View, rt};
        use crate::tasks::{Kind, RunContext, Schedule, ScheduledTask};

        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&runtime, async {
            let now: u64 = 1_800_000_000;
            let four_days_ago = now - 4 * 86_400;
            let one_day_ago = now - 86_400;

            let make_thread = |updated_at: u64| {
                let mut t = Thread::new(None, "claude".into(), "full".into());
                t.updated_at = updated_at;
                t.items.push(ChatItem::User("hello".into()));
                t.items.push(ChatItem::TurnEnd { at: Some(updated_at), ms: None, usage: None });
                t
            };

            let old_idle = make_thread(four_days_ago);
            let old_idle_id = old_idle.id;

            let recent = make_thread(one_day_ago);
            let recent_id = recent.id;

            let mut exempt = make_thread(four_days_ago);
            exempt.auto_archive_exempt = true;
            let exempt_id = exempt.id;

            let running = make_thread(four_days_ago);
            let running_id = running.id;

            let shown = make_thread(four_days_ago);
            let shown_id = shown.id;

            let mut approval = make_thread(four_days_ago);
            approval.items.push(ChatItem::Approval {
                request_id: "req-1".into(),
                title: "Approve".into(),
                detail: None,
                options: Vec::new(),
                decision: None,
            });
            let approval_id = approval.id;

            let task_bound = make_thread(four_days_ago);
            let task_bound_id = task_bound.id;

            let mut store = Store::default();
            store.auto_archive_days = Some(3);
            store.threads = vec![old_idle, recent, exempt, running, shown, approval, task_bound];
            store.tasks.push(ScheduledTask::new(
                "keep alive".into(),
                "ping".into(),
                Schedule { kind: Kind::Every, expr: "1h".into(), timezone: String::new() },
                Target::Thread(task_bound_id),
                RunContext::default(),
            ));

            let mut shared = Shared::new(store);
            shared.running.insert(running_id);
            let mut view = View::new(Rc::new(()), None);
            view.active = Some(shown_id);
            shared.views.insert(1, view);

            let spawner: rt::Spawner = Rc::new(|fut| {
                tokio::task::spawn_local(fut);
            });
            let engine = rt::Model::new(spawner, |_| {}, |_| Engine {
                shared: Rc::new(RefCell::new(shared)),
                publishing: false,
                migrating_servers: HashSet::new(),
            });

            let archived = engine.update(|e, cx| e.sweep_auto_archive_at(now, cx));
            assert_eq!(archived, vec![old_idle_id]);

            engine.update(|e, _| {
                let s = e.s();
                let t = s.thread(old_idle_id).unwrap();
                assert!(t.settled);
                assert_eq!(t.settled_at, Some(four_days_ago));
                for id in [recent_id, exempt_id, running_id, shown_id, approval_id, task_bound_id] {
                    assert!(!s.thread(id).unwrap().settled, "thread {id} should not be auto-archived");
                }
            });

            // Sending a message with `compact_first: true` to an archived thread
            // unarchives it and queues `/compact` atomically before the message.
            engine.update(|e, cx| {
                // Keep thread marked running so dispatch_prompt doesn't spawn an external agl process.
                e.sm().running.insert(old_idle_id);
                let msg = UserMessage {
                    text: "continue work".into(),
                    compact_first: true,
                    ..Default::default()
                };
                e.enqueue(old_idle_id, msg, cx);
                let s = e.s();
                let t = s.thread(old_idle_id).unwrap();
                assert!(!t.settled);
                assert_eq!(t.settled_at, None);
                assert!(!t.auto_archive_exempt);
                let queue = s.pending_prompts.get(&old_idle_id).unwrap();
                assert_eq!(queue.len(), 2);
                assert_eq!(queue[0].message.text, "/compact");
                assert_eq!(queue[1].message.text, "continue work");
                assert!(!queue[1].message.compact_first);
            });
        });
    }

    #[test]
    fn proactive_idle_compaction_triggers_once_in_pre_expiry_window() {
        use std::{cell::RefCell, collections::HashSet, rc::Rc};
        use super::{ChatItem, Engine, Shared, Store, Thread, rt};
        use crate::threads::{ContextUsage, IdleCompaction};

        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&runtime, async {
            let ended_at: u64 = 1_800_000_000;
            let expires_at = ended_at + 3600;

            let mut claude = Thread::new(None, "claude".into(), "full".into());
            claude.updated_at = ended_at;
            claude.context = Some(ContextUsage { tokens: 260_000, window: Some(1_000_000), cache_ttl_secs: Some(3600) });
            claude.items.push(ChatItem::User("big task".into()));
            claude.items.push(ChatItem::TurnEnd { at: Some(ended_at), ms: None, usage: None });
            let claude_id = claude.id;

            let mut codex = Thread::new(None, "codex".into(), "full".into());
            codex.updated_at = ended_at;
            codex.context = Some(ContextUsage { tokens: 260_000, window: Some(1_000_000), cache_ttl_secs: Some(3600) });
            codex.items.push(ChatItem::User("big task".into()));
            codex.items.push(ChatItem::TurnEnd { at: Some(ended_at), ms: None, usage: None });

            let mut store = Store::default();
            store.idle_compaction = IdleCompaction::BeforeCacheExpires;
            store.threads = vec![claude, codex];

            let spawner: rt::Spawner = Rc::new(|fut| {
                tokio::task::spawn_local(fut);
            });
            let engine = rt::Model::new(spawner, |_| {}, |_| Engine {
                shared: Rc::new(RefCell::new(Shared::new(store))),
                publishing: false,
                migrating_servers: HashSet::new(),
            });

            // Before the 2-minute lead window: nothing runs.
            assert!(engine.update(|e, cx| e.sweep_idle_compaction_at(expires_at - 180, cx)).is_empty());

            // Inside the window: only Claude compacts, and only once per turn.
            let compacted = engine.update(|e, cx| e.sweep_idle_compaction_at(expires_at - 60, cx));
            assert_eq!(compacted, vec![claude_id]);
            assert!(engine.update(|e, cx| e.sweep_idle_compaction_at(expires_at - 30, cx)).is_empty());

            engine.update(|e, _| {
                let s = e.s();
                let queue = s.pending_prompts.get(&claude_id).unwrap();
                assert_eq!(queue.len(), 1);
                assert_eq!(queue[0].message.text, "/compact");
            });
        });
    }

    #[test]
    fn route_switch_migrates_remote_threads_without_orphaning_workspace() {
        use std::{cell::RefCell, collections::HashSet, path::PathBuf, rc::Rc};
        use super::{ChatItem, Engine, Shared, Store, Thread, live, rt};
        use crate::{sync::Incoming, threads::Workspace};

        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&runtime, async {
            let old_route = "peer:deadbeef12345678";
            let new_route = "dev_afbca35d85bba7ddbbfc9254";
            let ws_id = "03176d7db3cd4c3baaecf33c53beca21";
            let project = PathBuf::from("/Users/idoubi/code/douchat-tanstack");

            let mut ws = Workspace::new("mini".into(), Some("🦊".into()), Some(old_route.into()), Some("mini".into()));
            ws.id = ws_id.into();
            ws.projects = vec![project.clone()];

            let mut existing = Thread::new(Some(project.clone()), "antigravity".into(), "full".into());
            existing.id = 95_001;
            existing.title = "yesterday thread".into();
            existing.workspace = Some(ws_id.into());
            existing.machine = Some(old_route.into());
            existing.machine_name = Some("mini".into());
            existing.items = vec![ChatItem::User("hi".into()), ChatItem::Assistant("hello".into())];
            let hash = crate::sync::content_hash(&existing.items);

            let mut store = Store::default();
            store.workspaces = vec![ws.clone()];
            store.threads = vec![existing.clone()];

            let mut shared = Shared::new(store);
            // Keep `old_route` in `hosts` so `machine_gone(old_route)` is false,
            // reproducing an active old connection when the new route takes over.
            shared.hosts.push(crate::remote::Device {
                id: old_route.into(),
                name: "mini".into(),
                app: None,
                is_self: false,
                via_account: false,
                account_online: false,
                shares: true,
                peer: None,
                requires_pairing: false,
                direct: None,
                relay_rtt: None,
                last_seen_at: None,
                ssh: false,
                version: None,
                self_update: false,
                server: false,
            });

            let spawner: rt::Spawner = Rc::new(|fut| {
                tokio::task::spawn_local(fut);
            });
            let engine = rt::Model::new(spawner, |_| {}, |_| Engine {
                shared: Rc::new(RefCell::new(shared)),
                publishing: false,
                migrating_servers: HashSet::new(),
            });

            // 1. Incoming::Workspaces switches the workspace to `new_route`: existing
            //    threads must migrate too so `workspace_of` still matches.
            let mut remote_ws = ws.clone();
            remote_ws.device = None;
            remote_ws.device_name = None;
            engine.update(|e, cx| {
                e.apply_incoming(
                    Incoming::Workspaces {
                        machine: new_route.into(),
                        name: "mini".into(),
                        list: vec![remote_ws],
                    },
                    cx,
                );
            });
            engine.update(|e, _| {
                let s = e.s();
                let t = s.thread(95_001).unwrap();
                assert_eq!(t.machine.as_deref(), Some(new_route));
                assert_eq!(s.store.workspace_of(t).map(|w| w.id.as_str()), Some(ws_id));
            });

            // 2. Updates arriving on `new_route` are accepted; a stale unload or update
            //    from `old_route` does not delete or steal the migrated thread back.
            let mut updated_meta = existing.meta_clone();
            updated_meta.title = "updated on new route".into();
            engine.update(|e, cx| {
                e.apply_update(
                    new_route.into(),
                    live::Update {
                        id: 95_001,
                        deleted: false,
                        meta: Some(updated_meta),
                        from: 2,
                        items: Vec::new(),
                        len: 2,
                        content: hash,
                        live: live::Live::default(),
                        more: false,
                    },
                    cx,
                );
                let mut stale_meta = existing.meta_clone();
                stale_meta.title = "stale from old route".into();
                e.apply_update(
                    old_route.into(),
                    live::Update {
                        id: 95_001,
                        deleted: false,
                        meta: Some(stale_meta),
                        from: 2,
                        items: Vec::new(),
                        len: 2,
                        content: hash,
                        live: live::Live::default(),
                        more: false,
                    },
                    cx,
                );
                e.unload_machine(old_route, cx);
            });
            engine.update(|e, _| {
                let s = e.s();
                let t = s.thread(95_001).expect("migrated thread must survive old route unload");
                assert_eq!(t.machine.as_deref(), Some(new_route));
                assert_eq!(t.title, "updated on new route");
                assert_eq!(s.store.workspace_of(t).map(|w| w.id.as_str()), Some(ws_id));
            });

            // 3. Even if a thread was still tagged with `old_route` while its workspace
            //    already lives on `new_route` and `old_route` is not gone, `apply_update`
            //    on `new_route` migrates it instead of silently dropping the update.
            engine.update(|e, cx| {
                e.sm().thread_mut(95_001).unwrap().machine = Some(old_route.into());
                let mut meta = existing.meta_clone();
                meta.title = "recovered via apply_update".into();
                e.apply_update(
                    new_route.into(),
                    live::Update {
                        id: 95_001,
                        deleted: false,
                        meta: Some(meta),
                        from: 2,
                        items: Vec::new(),
                        len: 2,
                        content: hash,
                        live: live::Live::default(),
                        more: false,
                    },
                    cx,
                );
            });
            engine.update(|e, _| {
                let s = e.s();
                let t = s.thread(95_001).unwrap();
                assert_eq!(t.machine.as_deref(), Some(new_route));
                assert_eq!(t.title, "recovered via apply_update");
                assert_eq!(s.store.workspace_of(t).map(|w| w.id.as_str()), Some(ws_id));
            });
        });
    }
}
