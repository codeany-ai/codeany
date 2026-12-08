//! The desktop's view of the independent CodeAny service. Window handles
//! stay on the GPUI thread. Only the service writes conversation records.
use crate::{
    bots::Group,
    desktop_core::{Action, BotProfile, Snapshot, client},
    hub::{HubEvent, Shared},
    tasks::ScheduledTask,
    threads::{Store, UserMessage},
};
use anyhow::Context as _;
use futures::{StreamExt as _, channel::mpsc};
use gpui_kit::*;
use serde_json::{Value, json};
use std::{cell::RefCell, collections::HashMap, rc::Rc};

pub struct Hub {
    shared: Rc<RefCell<Shared>>,
    instance: String,
    revision: u64,
    async_actions: mpsc::UnboundedSender<Value>,
    _async_worker: Task<()>,
    _updates: Task<()>,
}

impl EventEmitter<HubEvent> for Hub {}
struct GlobalHub(Entity<Hub>);
impl Global for GlobalHub {}

pub fn hub(cx: &mut App) -> Entity<Hub> {
    cx.global::<GlobalHub>().0.clone()
}

pub fn init(snapshot: Snapshot, cx: &mut App) {
    cx.set_global(crate::desktop_core::ServiceUpgradeStatus(
        crate::desktop_core::pending_upgrade(),
    ));
    let hub = cx.new(|cx| Hub::new(snapshot, cx));
    cx.set_global(GlobalHub(hub));
}

fn sync_service_upgrade_status(cx: &mut App) {
    let next = crate::desktop_core::pending_upgrade();
    let changed = cx
        .try_global::<crate::desktop_core::ServiceUpgradeStatus>()
        .is_none_or(|current| current.0 != next);
    if changed {
        cx.set_global(crate::desktop_core::ServiceUpgradeStatus(next));
    }
}

/// Immediately switch to the updated background service instead of waiting for
/// active local tasks to finish.
pub fn restart_service_now(cx: &mut App) {
    if crate::desktop_core::pending_upgrade().is_none_or(|p| p.switching) {
        return;
    }
    crate::desktop_core::set_pending_upgrade_switching(true);
    sync_service_upgrade_status(cx);
    cx.spawn(async move |cx| {
        let result = crate::rt::blocking(crate::desktop_core::force_upgrade_service).await;
        cx.update(|cx| {
            sync_service_upgrade_status(cx);
            if let Err(err) = result {
                let hub = hub(cx);
                hub.update(cx, |_, cx| {
                    Hub::report::<()>(Err(err), cx);
                });
            }
        });
    })
    .detach();
}

impl Hub {
    fn new(initial: Snapshot, cx: &mut Context<Self>) -> Self {
        let updates = cx.spawn(async move |this, cx| {
            let mut last_attach_error = None;
            let mut idle_since: Option<std::time::Instant> = None;
            loop {
                let Ok((base_instance, base_revision)) = this.update(cx, |h, _| (h.instance.clone(), h.revision)) else {
                    break;
                };
                let params = json!({"instance":base_instance,"since":base_revision,"wait":true,"deltas":true});
                let reply = crate::rt::blocking(move || -> anyhow::Result<Option<Snapshot>> {
                    let value = crate::device_cli::desktop_call("snapshot", params)?;
                    Ok(serde_json::from_value(value)?)
                })
                .await;
                match reply {
                    Ok(Some(update)) => {
                        if this.update(cx, |h, cx| {
                            // Opening a newly created bot or group may already
                            // have advanced the view while this poll was in flight.
                            if h.instance == base_instance && h.revision == base_revision {
                                h.apply(update, cx);
                            }
                        }).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        idle_since = None;
                        let pending = crate::desktop_core::pending_upgrade().is_some();
                        if pending {
                            crate::desktop_core::set_pending_upgrade_switching(true);
                            let _ = cx.update(sync_service_upgrade_status);
                            crate::rt::sleep(std::time::Duration::from_millis(250)).await;
                        } else {
                            eprintln!("codeany: lost connection to the background service: {err:#}");
                            crate::rt::sleep(std::time::Duration::from_secs(1)).await;
                        }
                        match crate::rt::blocking(crate::desktop_core::attach).await {
                            Ok(()) => last_attach_error = None,
                            Err(err) => {
                                let detail = format!("{err:#}");
                                if last_attach_error.as_ref() != Some(&detail) {
                                    last_attach_error = Some(detail);
                                    let _ = this.update(cx, |_, cx| Self::report::<()>(Err(err), cx));
                                }
                            }
                        }
                        let _ = cx.update(sync_service_upgrade_status);
                        continue;
                    }
                }
                if let Some(pending) = crate::desktop_core::pending_upgrade() {
                    let local_idle = this
                        .read_with(cx, |h, _| h.shared.borrow().is_idle())
                        .unwrap_or(false);
                    if local_idle && !pending.switching {
                        let since = *idle_since.get_or_insert_with(std::time::Instant::now);
                        // Client-driven handoff for older services that do not
                        // support `defer_restart`; also a safety fallback if a
                        // server-managed handoff has been idle for an unusually
                        // long time.
                        let wait = if pending.server_managed {
                            std::time::Duration::from_secs(12)
                        } else {
                            std::time::Duration::from_secs(2)
                        };
                        if since.elapsed() >= wait {
                            crate::desktop_core::set_pending_upgrade_switching(true);
                            let _ = cx.update(sync_service_upgrade_status);
                            if let Err(err) =
                                crate::rt::blocking(crate::desktop_core::complete_pending_upgrade)
                                    .await
                            {
                                eprintln!(
                                    "codeany: deferred service upgrade handoff failed: {err:#}"
                                );
                            }
                            idle_since = None;
                        }
                    } else if !local_idle {
                        idle_since = None;
                    }
                } else {
                    idle_since = None;
                }
                let _ = cx.update(sync_service_upgrade_status);
            }
        });
        let (async_actions, mut async_rx) = mpsc::unbounded::<Value>();
        let async_worker = cx.spawn(async move |this, cx| {
            while let Some(payload) = async_rx.next().await {
                let reply = crate::rt::blocking(move || {
                    crate::device_cli::desktop_call("act", payload)
                })
                .await;
                let ok = this
                    .update(cx, |_, cx| {
                        let result = reply.and_then(|ack| client::record_ack(&ack).map(drop));
                        if let Err(err) = result {
                            Self::report::<()>(Err(err), cx);
                        }
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        });
        let mut hub = Self {
            shared: Rc::new(RefCell::new(Shared::new(Store::default()))),
            instance: String::new(),
            revision: 0,
            async_actions,
            _async_worker: async_worker,
            _updates: updates,
        };
        hub.apply(initial, cx);
        hub
    }

    pub(crate) fn shared(&self) -> Rc<RefCell<Shared>> {
        self.shared.clone()
    }

    fn apply(&mut self, mut update: Snapshot, cx: &mut Context<Self>) {
        if !client::current(&update)
            || (update.instance == self.instance && update.revision <= self.revision)
        {
            return;
        }
        let mut s = self.shared.borrow_mut();
        // Some navigation changes are collected until the next save. Flush
        // them before replacing the view; a newer write wins over this poll.
        if self.revision != 0 {
            if let Err(err) = client::save(&s.store) {
                eprintln!("codeany: saving desktop edits: {err:#}");
                return;
            }
            if !client::current(&update) {
                return;
            }
        }
        if update
            .prefixes
            .iter()
            .any(|(id, from)| s.thread(*id).is_none_or(|t| t.items.len() < *from))
        {
            self.revision = 0;
            return;
        }
        let mut old: HashMap<_, _> = s.store.threads.drain(..).map(|t| (t.id, t)).collect();
        for mut t in update.threads {
            if let Some(from) = update.prefixes.get(&t.id) {
                let previous = old.get_mut(&t.id).expect("validated transcript prefix");
                previous.items.truncate(*from);
                previous.items.append(&mut t.items);
                t.items = std::mem::take(&mut previous.items);
            }
            old.insert(t.id, t);
        }
        s.store.threads = update
            .order
            .iter()
            .filter_map(|id| old.remove(id))
            .collect();
        // A journal reset has no history of what changed while disconnected.
        if update.reset && self.revision != 0 {
            update
                .events
                .extend(old.into_keys().map(HubEvent::ThreadRemoved));
            update
                .events
                .extend([HubEvent::WorkspacesChanged, HubEvent::TasksChanged]);
            update.events.extend(
                update
                    .agents
                    .iter()
                    .map(|(m, _)| HubEvent::AgentsDetected(m.clone())),
            );
        }
        if let Err(err) = crate::desktop_core::set_preferences(&mut s.store, &update.prefs) {
            eprintln!("codeany: incompatible service preferences: {err}");
            return;
        }
        s.store.workspaces = update.workspaces;
        s.store.tasks = update.tasks;
        s.store.bots = update.bots;
        s.store.groups = update.groups;
        s.store.publish_project_names();
        client::reset(&s.store);
        s.running = update.running;
        s.member_turns = update.member_turns;
        s.active_peer_exchanges = update.active_peer_exchanges;
        s.client_group_queued = update.group_queued;
        s.client_cloud_running = update.cloud_running;
        s.pending_prompts = update.pending;
        s.notes = update.notes;
        s.unread = update.unread;
        s.unloaded_remote = update
            .unloaded_remote
            .into_iter()
            .map(|id| (id, crate::hub::RemoteTranscript { len: 1, content: 0 }))
            .collect();
        s.loading_remote = update.loading_remote;
        s.load_errors = update.load_errors;
        let visible: Vec<_> = s.views.values().filter_map(|v| v.active).collect();
        for id in visible {
            if s.unread.remove(&id) {
                let _ = client::action(Action::Read(id));
            }
            let unloaded_members: Vec<u64> = if s.thread(id).is_some_and(|t| t.group.is_some()) {
                s.store
                    .threads
                    .iter()
                    .filter(|t| {
                        t.member_of == Some(id)
                            && s.unloaded_remote.contains_key(&t.id)
                            && !s.loading_remote.contains(&t.id)
                            && !s.load_errors.contains_key(&t.id)
                    })
                    .map(|t| t.id)
                    .collect()
            } else {
                Vec::new()
            };
            let need_self = s.unloaded_remote.contains_key(&id)
                && !s.loading_remote.contains(&id)
                && !s.load_errors.contains_key(&id);
            if need_self || !unloaded_members.is_empty() {
                if need_self {
                    s.loading_remote.insert(id);
                }
                for member in unloaded_members {
                    s.loading_remote.insert(member);
                }
                let _ = client::action(Action::LoadThread(id));
            }
        }
        s.remote_steer = update.steer;
        s.tasks = update.background;
        s.tasks_seen_at = update.seen_at;
        crate::remote::update_client_names(update.name, &update.hosts);
        s.hosts = update.hosts;
        s.agents_cache = update.agents.into_iter().collect();
        client::set_reach(update.reach);
        client::set_bots_unsupported(update.bots_unsupported);
        self.instance = update.instance;
        self.revision = update.revision;
        drop(s);
        for event in update.events {
            if matches!(&event, HubEvent::AgentsDetected(None)) {
                crate::agl_bridge::invalidate_agent_copies();
            }
            cx.emit(event);
        }
        cx.notify();
    }

    fn report<T>(result: anyhow::Result<T>, cx: &mut Context<Self>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(err) => {
                let detail = format!("{err:#}");
                eprintln!("codeany: {detail}");
                if let Some(win) = cx.active_window() {
                    let _ = win.update(cx, |_, window, cx| {
                        window.prompt(
                            PromptLevel::Warning,
                            "CodeAny",
                            Some(&detail),
                            &[PromptButton::ok("OK")],
                            cx,
                        )
                    });
                }
                None
            }
        }
    }

    fn request(&self, act: Action) -> anyhow::Result<serde_json::Value> {
        client::save(&self.shared.borrow().store)?;
        client::action_result(act)
    }

    fn ask(&mut self, act: Action, cx: &mut Context<Self>) -> bool {
        Self::report(self.request(act), cx).is_some()
    }

    /// Flush any local store edits and run `act` off the UI thread in FIFO order
    /// so sending messages (especially to remote devices) never freezes input.
    fn ask_async(&mut self, act: Action, cx: &mut Context<Self>) -> bool {
        let result = client::save(&self.shared.borrow().store)
            .and_then(|()| serde_json::to_value(act).map_err(anyhow::Error::from));
        let Some(payload) = Self::report(result, cx) else {
            return false;
        };
        if self.async_actions.unbounded_send(payload).is_err() {
            Self::report::<()>(Err(anyhow::anyhow!("CodeAny action queue closed")), cx);
            return false;
        }
        true
    }

    /// Selection consults the view immediately. Read back a newly created
    /// thread before the caller tries to navigate to it.
    fn ask_chat(&mut self, act: Action, cx: &mut Context<Self>) -> Option<u64> {
        let result = self.request(act).and_then(|value| {
            let id = value
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("CodeAny returned no chat ID"))?;
            if self.shared.borrow().thread(id).is_none() {
                let params = json!({"instance":self.instance,"since":self.revision,"deltas":true});
                let snapshot = crate::device_cli::desktop_call("snapshot", params)?;
                self.apply(serde_json::from_value(snapshot)?, cx);
                anyhow::ensure!(
                    self.shared.borrow().thread(id).is_some(),
                    "the chat is no longer available"
                );
            }
            Ok(id)
        });
        Self::report(result, cx)
    }

    pub fn create_bot(
        &mut self,
        profile: BotProfile,
        preferred_agent: Option<String>,
        access: String,
        workspace: Option<String>,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let result = self.request(Action::CreateBot { profile, preferred_agent, access, workspace })
            .and_then(|value| serde_json::from_value(value).context("CodeAny returned no bot ID"));
        Self::report(result, cx)
    }

    pub fn edit_bot_profile(&mut self, id: &str, profile: BotProfile, cx: &mut Context<Self>) -> bool {
        self.ask(Action::EditBotProfile { id: id.into(), profile }, cx)
    }

    pub fn delete_bot(&mut self, id: &str, cx: &mut Context<Self>) {
        self.ask(Action::DeleteBot(id.into()), cx);
    }
    pub fn bot_chat(&mut self, id: &str, cx: &mut Context<Self>) -> Option<u64> {
        self.ask_chat(Action::BotChat(id.into()), cx)
    }

    pub fn bot_chat_result(&mut self, id: &str, cx: &mut Context<Self>) -> Result<u64, String> {
        self.request(Action::BotChat(id.into()))
            .and_then(|value| {
                let chat_id = value
                    .as_u64()
                    .ok_or_else(|| anyhow::anyhow!("CodeAny returned no chat ID"))?;
                if self.shared.borrow().thread(chat_id).is_none() {
                    let params = json!({"instance":self.instance,"since":self.revision,"deltas":true});
                    let snapshot = crate::device_cli::desktop_call("snapshot", params)?;
                    self.apply(serde_json::from_value(snapshot)?, cx);
                    anyhow::ensure!(
                        self.shared.borrow().thread(chat_id).is_some(),
                        "the chat is no longer available"
                    );
                }
                Ok(chat_id)
            })
            .map_err(|err| format!("{err:#}"))
    }

    pub fn import_cloud_bots(
        &mut self,
        base_url: String,
        agents: Vec<crate::fastclaw::RemoteAgent>,
        workspace: Option<String>,
        device: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<Vec<crate::bots::Bot>, String> {
        self.request(Action::ImportCloudBots { base_url, agents, workspace, device })
            .and_then(|value| {
                let bots: Vec<crate::bots::Bot> =
                    serde_json::from_value(value).context("CodeAny returned invalid cloud bots")?;
                let missing = bots
                    .iter()
                    .any(|b| self.shared.borrow().store.bot(&b.id).is_none());
                if missing {
                    let params = json!({"instance":self.instance,"since":self.revision,"deltas":true});
                    let snapshot = crate::device_cli::desktop_call("snapshot", params)?;
                    self.apply(serde_json::from_value(snapshot)?, cx);
                }
                Ok(bots)
            })
            .map_err(|err| format!("{err:#}"))
    }

    pub fn sync_grok_bot(
        &mut self,
        entry: crate::grok_bot::PublicBotEntry,
        workspace: Option<String>,
        device: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<crate::bots::Bot, String> {
        self.request(Action::SyncGrokBot { entry, workspace, device })
            .and_then(|value| {
                let bot: crate::bots::Bot =
                    serde_json::from_value(value).context("CodeAny returned invalid Grok Bot")?;
                if self.shared.borrow().store.bot(&bot.id).is_none() {
                    let params = json!({"instance":self.instance,"since":self.revision,"deltas":true});
                    let snapshot = crate::device_cli::desktop_call("snapshot", params)?;
                    self.apply(serde_json::from_value(snapshot)?, cx);
                }
                Ok(bot)
            })
            .map_err(|err| format!("{err:#}"))
    }

    pub fn delete_grok_bot(&mut self, entry_id: String, device: Option<String>, cx: &mut Context<Self>) {
        self.ask(Action::DeleteGrokBot { entry_id, device }, cx);
    }
    pub fn save_group(
        &mut self,
        group: Group,
        workspace: Option<String>,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        self.ask_chat(Action::SaveGroup { group, workspace }, cx)
    }
    pub fn send_to_group(&mut self, id: u64, message: UserMessage, cx: &mut Context<Self>) -> bool {
        self.ask_async(Action::SendToGroup(id, message), cx)
    }
    pub fn stop_group(&mut self, id: u64, cx: &mut Context<Self>) {
        self.ask(Action::StopGroup(id), cx);
    }
    pub fn group_busy(&self, id: u64) -> Vec<String> {
        self.shared.borrow().group_busy(id)
    }

    pub fn enqueue(&mut self, id: u64, message: UserMessage, cx: &mut Context<Self>) -> bool {
        self.ask_async(Action::Enqueue(id, message), cx)
    }
    pub fn announce(&mut self, event: HubEvent, cx: &mut Context<Self>) {
        self.ask(Action::Announce(event), cx);
    }
    pub fn refresh_hosts(&mut self, cx: &mut Context<Self>) {
        self.ask(Action::RefreshHosts, cx);
    }
    pub fn detect_agents(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
        self.ask(Action::Detect(machine), cx);
    }
    pub fn dispatch_prompt(&mut self, id: u64, steer: bool, cx: &mut Context<Self>) {
        self.ask(Action::Dispatch(id, steer), cx);
    }
    pub fn remove_pending_prompt(&mut self, id: u64, turn: &str, cx: &mut Context<Self>) {
        self.ask(Action::RemovePending(id, turn.into()), cx);
    }
    pub fn retry_pending_prompt(&mut self, id: u64, turn: &str, cx: &mut Context<Self>) {
        self.ask(Action::RetryPending(id, turn.into()), cx);
    }
    pub fn stop(&mut self, id: u64, cx: &mut Context<Self>) {
        self.ask(Action::Stop(id), cx);
    }
    pub fn answer(&mut self, id: u64, request: String, decision: &str, cx: &mut Context<Self>) {
        self.ask(Action::Answer(id, request, decision.into()), cx);
    }
    pub fn answer_question(
        &mut self,
        id: u64,
        request: String,
        answers: Option<std::collections::HashMap<String, Vec<String>>>,
        cx: &mut Context<Self>,
    ) {
        self.ask(Action::AnswerQuestion(id, request, answers), cx);
    }
    pub fn delete_workspace(&mut self, id: &str, cx: &mut Context<Self>) {
        self.ask(Action::DeleteWorkspace(id.into()), cx);
    }
    pub fn remove_thread(&mut self, id: u64, propagate: bool, cx: &mut Context<Self>) {
        self.ask(Action::RemoveThread(id, propagate), cx);
    }
    pub fn save_task(&mut self, task: ScheduledTask, cx: &mut Context<Self>) {
        self.ask(Action::SaveTask(task), cx);
    }
    pub fn delete_task(&mut self, id: &str, cx: &mut Context<Self>) {
        self.ask(Action::DeleteTask(id.into()), cx);
    }
    pub fn set_task_enabled(&mut self, id: &str, on: bool, cx: &mut Context<Self>) {
        self.ask(Action::EnableTask(id.into(), on), cx);
    }
    pub fn run_task_now(&mut self, id: &str, cx: &mut Context<Self>) {
        self.ask(Action::RunTask(id.into()), cx);
    }
    pub fn load_remote_thread(&mut self, id: u64, cx: &mut Context<Self>) {
        self.ask(Action::LoadThread(id), cx);
    }
}

/// A window and its panel, as [`crate::hub::View::handle`] keeps them.
pub(crate) struct WindowRef {
    pub window: AnyWindowHandle,
    pub panel: WeakEntity<crate::agent_panel::AgentPanel>,
}

impl WindowRef {
    pub fn view(
        window: AnyWindowHandle,
        panel: WeakEntity<crate::agent_panel::AgentPanel>,
        workspace: Option<String>,
    ) -> crate::hub::View {
        crate::hub::View::new(Rc::new(WindowRef { window, panel }), workspace)
    }

    pub fn of(view: &crate::hub::View) -> &WindowRef {
        view.handle
            .downcast_ref::<WindowRef>()
            .expect("a view's handle is its window")
    }
}

/// Forget the panels of windows that closed (an editor window can keep its
/// main window's panel alive).
pub(crate) fn prune(shared: &mut Shared, cx: &App) {
    let alive: Vec<WindowId> = cx.windows().iter().map(|w| w.window_id()).collect();
    shared.prune(|view| alive.contains(&WindowRef::of(view).window.window_id()));
}
