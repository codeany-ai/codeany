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
    bots::{self, Bot, Group},
    hub::{Engine, HubEvent, PendingPrompt, Shared},
    live::{Patch, Reach},
    rt::{self, Cx, Signal},
    tasks::ScheduledTask,
    threads::{Store, Thread, UserMessage, Workspace},
};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const PROTOCOL: u64 = 1;
const BUILD_ID: &str = env!("CODEANY_BUILD_ID");
const DEFERRED_IDLE_DEBOUNCE: Duration = Duration::from_secs(2);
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
static DRAINING_FOR_UPGRADE: AtomicBool = AtomicBool::new(false);
static DEFERRED_RESTART_READY: AtomicBool = AtomicBool::new(false);
static DEFERRED_WAITER_ACTIVE: AtomicBool = AtomicBool::new(false);
static DEFERRED_RESTART_NOTIFY: LazyLock<tokio::sync::Notify> =
    LazyLock::new(tokio::sync::Notify::new);
static DEFERRED_RESTART_EXE: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

pub fn subscribe_clock() -> tokio::sync::watch::Receiver<u64> {
    CLOCK.subscribe()
}

/// True once a newer desktop has asked this service to hand off after current
/// local work finishes. Used to pause starting new scheduled tasks while draining.
pub fn is_draining_for_upgrade() -> bool {
    DRAINING_FOR_UPGRADE.load(Ordering::Acquire)
}

/// True only when the deferred-restart waiter has confirmed local work is idle
/// and signaled `serve::run` to exit and hand off to the updated binary.
pub fn is_deferred_restarting() -> bool {
    DEFERRED_RESTART_READY.load(Ordering::Acquire)
}

pub fn take_deferred_restart_exe() -> Option<std::path::PathBuf> {
    DEFERRED_RESTART_EXE.lock().unwrap().take()
}

/// Future resolved once a deferred desktop upgrade is ready to swap binaries.
pub async fn deferred_restart_requested() {
    if DEFERRED_RESTART_READY.load(Ordering::Acquire) {
        return;
    }
    DEFERRED_RESTART_NOTIFY.notified().await;
}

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

fn hello_payload(local_idle: bool, deferred_upgrade: bool) -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "protocol": PROTOCOL,
        "build": BUILD_ID,
        "pid": std::process::id(),
        "instance": *INSTANCE,
        "executable": std::env::current_exe().ok(),
        "local_idle": local_idle,
        "deferred_upgrade": deferred_upgrade,
    })
}

fn schedule_deferred_restart(
    engine: &rt::Model<Engine>,
    target_exe: Option<std::path::PathBuf>,
) -> Result<Value> {
    if let Some(ref exe) = target_exe {
        anyhow::ensure!(
            exe.is_absolute() && exe.parent().is_some_and(|dir| dir.is_dir()),
            "invalid restart target executable"
        );
    }
    *DEFERRED_RESTART_EXE.lock().unwrap() = target_exe;
    DRAINING_FOR_UPGRADE.store(true, Ordering::Release);
    let local_idle = engine.update(|e, _| e.shared().borrow().is_idle());
    if !DEFERRED_WAITER_ACTIVE.swap(true, Ordering::AcqRel) {
        let engine = engine.clone();
        tokio::task::spawn_local(async move {
            let mut clock = CLOCK.subscribe();
            let mut idle_since: Option<std::time::Instant> = None;
            loop {
                let idle = engine.update(|e, _| e.shared().borrow().is_idle());
                if idle {
                    let since = *idle_since.get_or_insert_with(std::time::Instant::now);
                    let elapsed = since.elapsed();
                    if elapsed >= DEFERRED_IDLE_DEBOUNCE {
                        let target_ready = DEFERRED_RESTART_EXE
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_none_or(|p| p.is_file());
                        if !target_ready && elapsed < Duration::from_secs(30) {
                            let _ = tokio::time::timeout(
                                Duration::from_millis(250),
                                clock.changed(),
                            )
                            .await;
                            continue;
                        }
                        eprintln!("codeany: local work finished; handing off to updated service");
                        DEFERRED_RESTART_READY.store(true, Ordering::SeqCst);
                        DEFERRED_RESTART_NOTIFY.notify_waiters();
                        break;
                    }
                    let _ = tokio::time::timeout(
                        DEFERRED_IDLE_DEBOUNCE - elapsed,
                        clock.changed(),
                    )
                    .await;
                } else {
                    idle_since = None;
                    let _ = tokio::time::timeout(Duration::from_secs(1), clock.changed()).await;
                }
            }
        });
    }
    Ok(json!({ "scheduled": true, "local_idle": local_idle }))
}

pub fn start(engine: &rt::Model<Engine>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Value, Response)>();
    let _ = REQUESTS.set(tx);
    let engine = engine.clone();
    tokio::task::spawn_local(async move {
        let mut history = DesktopHistory::default();
        while let Some((method, params, reply)) = rx.recv().await {
            if method == "hello" {
                let local_idle = engine.update(|e, _| e.shared().borrow().is_idle());
                let _ = reply.send(Ok(hello_payload(local_idle, is_draining_for_upgrade())));
                continue;
            }
            if method == "defer_restart" {
                let target = params["executable"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(std::path::PathBuf::from);
                let result = schedule_deferred_restart(&engine, target);
                let _ = reply.send(result);
                continue;
            }
            if method == "act" {
                match serde_json::from_value::<Action>(params) {
                    Ok(action) => {
                        match remote_bot_machine(&engine, &action) {
                            Ok(Some(machine)) => {
                                let engine = engine.clone();
                                tokio::task::spawn_local(async move {
                                    let result = act_remote_bot(engine, machine, action).await;
                                    let _ = reply.send(result);
                                });
                                continue;
                            }
                            Ok(None) => {
                                let result = engine.update(|engine, cx| act(engine, cx, action));
                                let _ = reply.send(result);
                            }
                            Err(err) => {
                                let _ = reply.send(Err(err));
                            }
                        }
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err.into()));
                    }
                }
                continue;
            }
            let result = engine.update(|engine, _| match method.as_str() {
                "snapshot" => snapshot(&engine.shared().borrow(), &params, &mut history),
                _ => bail!("unknown desktop method {method}"),
            });
            let _ = reply.send(result);
        }
    });
}

pub async fn request(method: &str, params: Value) -> Result<Value> {
    let sender = REQUESTS.get().context("CodeAny is starting")?;
    if sender.is_closed() {
        bail!("CodeAny is stopping");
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotProfile {
    pub name: String,
    pub avatar: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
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
    AnswerQuestion(u64, String, Option<std::collections::HashMap<String, Vec<String>>>),
    DeleteWorkspace(String),
    RemoveThread(u64, bool),
    SaveTask(ScheduledTask),
    DeleteTask(String),
    EnableTask(String, bool),
    RunTask(String),
    Read(u64),
    LoadThread(u64),
    CreateBot {
        profile: BotProfile,
        preferred_agent: Option<String>,
        access: String,
        workspace: Option<String>,
    },
    ImportCloudBots {
        base_url: String,
        agents: Vec<crate::fastclaw::RemoteAgent>,
        workspace: Option<String>,
        device: Option<String>,
    },
    SyncGrokBot {
        entry: crate::grok_bot::PublicBotEntry,
        workspace: Option<String>,
        device: Option<String>,
    },
    DeleteGrokBot {
        entry_id: String,
        device: Option<String>,
    },
    EditBotProfile {
        id: String,
        profile: BotProfile,
    },
    SaveBot {
        bot: Bot,
        memory: Option<(String, String)>,
    },
    DeleteBot(String),
    BotChat(String),
    SaveGroup {
        group: Group,
        workspace: Option<String>,
    },
    SendToGroup(u64, UserMessage),
    StopGroup(u64),
}

/// These ids name profile directories, including ids imported from older
/// installations. Only a single portable file name may reach the filesystem.
pub(crate) fn check_profile_id(id: &str) -> Result<()> {
    anyhow::ensure!(
        !id.is_empty()
            && id != "."
            && id != ".."
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c)),
        "invalid bot or group ID"
    );
    Ok(())
}

fn edit_memory(id: &str, before: &str, after: &str) -> Result<()> {
    let path = bots::memory_path(id);
    let current = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err.into()),
    };
    if current == after {
        return Ok(());
    }
    anyhow::ensure!(
        current == before,
        "This bot's memory changed. Reopen its settings to edit the latest memory."
    );
    std::fs::create_dir_all(crate::paths::bot_profile_dir(id))?;
    agl::config::write_private(&path, after.as_bytes())
}

fn check_chat(s: &Shared, id: u64) -> Result<()> {
    anyhow::ensure!(
        s.thread(id)
            .is_some_and(|t| t.machine.is_none() && t.group.is_some()),
        "this chat is no longer available on this device"
    );
    Ok(())
}

/// If `action` targets a bot, group, or bot/group chat on another device,
/// return that device's machine id so the action runs there via RPC.
/// Returns `Err` when an action explicitly targets an SSH server that does not
/// host its own CodeAny service, rather than silently mutating local state.
fn remote_bot_machine(engine: &rt::Model<Engine>, action: &Action) -> Result<Option<String>> {
    let check_remote = |machine: Option<String>| -> Result<Option<String>> {
        let Some(m) = machine else { return Ok(None) };
        if crate::ssh::is_ssh(&m) && !crate::ssh::keeps_own(&m) {
            let name = crate::remote::name_of(&m);
            bail!("{name} does not run a CodeAny service that hosts bots yet.");
        }
        Ok(Some(m))
    };
    engine.update(|e, _| {
        let shared = e.shared();
        let s = shared.borrow();
        let target = match action {
            Action::CreateBot { workspace, .. } => workspace
                .as_ref()
                .and_then(|id| s.store.workspaces.iter().find(|w| &w.id == id))
                .and_then(|w| w.device.clone()),
            Action::ImportCloudBots { device, workspace, .. }
            | Action::SyncGrokBot { device, workspace, .. } => device.clone().or_else(|| {
                workspace
                    .as_ref()
                    .and_then(|id| s.store.workspaces.iter().find(|w| &w.id == id))
                    .and_then(|w| w.device.clone())
            }),
            Action::DeleteGrokBot { device, .. } => device.clone(),
            Action::EditBotProfile { id, .. } | Action::DeleteBot(id) | Action::BotChat(id) => {
                s.store.bot(id).and_then(|b| b.device.clone())
            }
            Action::SaveGroup { group, workspace } => group.device.clone().or_else(|| {
                workspace
                    .as_ref()
                    .and_then(|id| s.store.workspaces.iter().find(|w| &w.id == id))
                    .and_then(|w| w.device.clone())
            }),
            Action::SendToGroup(id, _) | Action::StopGroup(id) => {
                if s.thread(*id).is_some_and(|t| t.group.is_some()) {
                    s.remote_owner(*id)
                } else {
                    None
                }
            }
            _ => None,
        };
        check_remote(target)
    })
}

async fn act_remote_bot(engine: rt::Model<Engine>, machine: String, action: Action) -> Result<Value> {
    let result = match action {
        Action::CreateBot { profile, preferred_agent, access, workspace } => {
            let reply = crate::live::ask(
                machine.clone(),
                "bots.create",
                json!({
                    "profile": profile,
                    "preferred_agent": preferred_agent,
                    "access": access,
                    "workspace": workspace,
                }),
            )
            .await
            .map_err(|err| anyhow!(err))?;
            let bot: Bot = serde_json::from_value(reply["bot"].clone())
                .context("remote device returned no bot")?;
            let id = bot.id.clone();
            engine.update(|e, cx| e.apply_remote_bot(machine, bot, cx));
            json!(id)
        }
        Action::EditBotProfile { id, profile } => {
            check_profile_id(&id)?;
            let reply = crate::live::ask(
                machine.clone(),
                "bots.edit_profile",
                json!({ "id": id, "profile": profile }),
            )
            .await
            .map_err(|err| anyhow!(err))?;
            let bot: Bot = serde_json::from_value(reply["bot"].clone())
                .context("remote device returned no bot")?;
            engine.update(|e, cx| e.apply_remote_bot(machine, bot, cx));
            Value::Null
        }
        Action::DeleteBot(id) => {
            check_profile_id(&id)?;
            crate::live::ask(machine.clone(), "bots.delete", json!({ "id": id }))
                .await
                .map_err(|err| anyhow!(err))?;
            engine.update(|e, cx| e.apply_remote_bot_deleted(&machine, &id, cx));
            Value::Null
        }
        Action::BotChat(id) => {
            check_profile_id(&id)?;
            let existing = engine.update(|e, _| {
                e.shared()
                    .borrow()
                    .store
                    .threads
                    .iter()
                    .filter(|t| {
                        t.machine.as_deref() == Some(machine.as_str())
                            && t.is_bot_chat()
                            && t.group.as_ref().is_some_and(|g| !g.messages.is_empty())
                            && t.bot.as_deref() == Some(id.as_str())
                    })
                    .max_by_key(|t| (!t.settled, t.updated_at, t.id))
                    .map(|t| t.id)
            });
            if let Some(chat_id) = existing {
                json!(chat_id)
            } else {
                let reply = crate::live::ask(machine.clone(), "bots.chat", json!({ "id": id }))
                    .await
                    .map_err(|err| anyhow!(err))?;
                let chat_id = reply["id"].as_u64().context("remote device returned no chat ID")?;
                if let Ok(thread) = serde_json::from_value::<Thread>(reply["thread"].clone()) {
                    engine.update(|e, cx| e.apply_remote_bot_thread(machine, thread, cx));
                }
                json!(chat_id)
            }
        }
        Action::ImportCloudBots { base_url, agents, workspace, .. } => {
            let reply = crate::live::ask(
                machine.clone(),
                "bots.import_cloud",
                json!({
                    "provider": crate::fastclaw::PROVIDER,
                    "base_url": base_url,
                    "agents": agents,
                    "workspace": workspace,
                }),
            )
            .await
            .map_err(|err| anyhow!(err))?;
            let bots: Vec<Bot> = serde_json::from_value(reply["bots"].clone())
                .context("remote device returned invalid cloud bots")?;
            let mut mirrored_bots = Vec::with_capacity(bots.len());
            engine.update(|e, cx| {
                for bot in bots {
                    let mut tagged = bot.clone();
                    tagged.device = Some(machine.clone());
                    mirrored_bots.push(tagged);
                    e.apply_remote_bot(machine.clone(), bot, cx);
                }
            });
            json!(mirrored_bots)
        }
        Action::SyncGrokBot { entry, workspace, .. } => {
            let reply = crate::live::ask(
                machine.clone(),
                "bots.sync_grok_bot",
                json!({ "entry": entry, "workspace": workspace }),
            )
            .await
            .map_err(|err| anyhow!(err))?;
            let bot: Bot = serde_json::from_value(reply["bot"].clone())
                .context("remote device returned invalid Grok Bot")?;
            let mut tagged = bot.clone();
            tagged.device = Some(machine.clone());
            engine.update(|e, cx| e.apply_remote_bot(machine.clone(), bot, cx));
            json!(tagged)
        }
        Action::DeleteGrokBot { entry_id, .. } => {
            let reply = crate::live::ask(
                machine.clone(),
                "bots.delete_grok_bot",
                json!({ "entry_id": entry_id }),
            )
            .await
            .map_err(|err| anyhow!(err))?;
            if let Some(deleted_id) = reply["deleted_id"].as_str() {
                engine.update(|e, cx| e.apply_remote_bot_deleted(&machine, deleted_id, cx));
            }
            Value::Null
        }
        Action::SaveGroup { mut group, workspace } => {
            check_profile_id(&group.id)?;
            group.device = None;
            let reply = crate::live::ask(
                machine.clone(),
                "groups.save",
                json!({ "group": group, "workspace": workspace }),
            )
            .await
            .map_err(|err| anyhow!(err))?;
            let chat_id = reply["id"].as_u64().context("remote device returned no chat ID")?;
            let saved_group: Group = serde_json::from_value(reply["group"].clone()).unwrap_or(group);
            let thread = serde_json::from_value::<Thread>(reply["thread"].clone()).ok();
            engine.update(|e, cx| e.apply_remote_group(machine, saved_group, thread, cx));
            json!(chat_id)
        }
        Action::SendToGroup(id, mut message) => {
            // Ensure any just-picked model/agent/access patch lands on the owner before dispatching.
            crate::live::flush_patches(&machine).await;
            if !message.images.is_empty() {
                message.images = crate::hub::resolve_attachments_for_target(
                    Some(&machine),
                    &message.images,
                    &message.attachment_machines,
                )
                .await
                .map_err(|err| anyhow!(err))?;
                message.attachment_machines.clear();
            }
            let reply = crate::live::ask(
                machine.clone(),
                "bots.send",
                json!({ "id": id, "message": message }),
            )
            .await
            .map_err(|err| anyhow!(err))?;
            if let Ok(thread) = serde_json::from_value::<Thread>(reply["thread"].clone()) {
                engine.update(|e, cx| e.apply_remote_bot_thread(machine, thread, cx));
            }
            reply.get("turns").cloned().unwrap_or_else(|| json!([]))
        }
        Action::StopGroup(id) => {
            crate::live::ask(machine, "bots.stop", json!({ "id": id }))
                .await
                .map_err(|err| anyhow!(err))?;
            Value::Null
        }
        _ => bail!("unsupported remote bot action"),
    };
    Ok(json!({"revision": *CLOCK.borrow(), "instance": *INSTANCE, "result": result}))
}

fn act(e: &mut Engine, cx: &mut Cx<Engine>, action: Action) -> Result<Value> {
    let mut result = Value::Null;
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
        Action::AnswerQuestion(id, req, answers) => e.answer_question(id, req, answers, cx),
        Action::DeleteWorkspace(id) => e.delete_workspace(&id, cx),
        Action::RemoveThread(id, propagate) => e.remove_thread(id, propagate, cx),
        Action::SaveTask(task) => e.save_task(task, cx),
        Action::DeleteTask(id) => e.delete_task(&id, cx),
        Action::EnableTask(id, enabled) => e.set_task_enabled(&id, enabled, cx),
        Action::RunTask(id) => e.run_task_now(&id, cx),
        Action::CreateBot { profile, preferred_agent, access, workspace } => {
            let (agent, model, effort) = match profile.agent.filter(|a| !a.is_empty()) {
                Some(agent) => (agent, profile.model.filter(|m| m != "default"), profile.effort),
                None => {
                    let shared = e.shared();
                    let s = shared.borrow();
                    let detected = s.agents_cache.get(&None)
                        .and_then(|result| result.as_deref().ok())
                        .unwrap_or_default();
                    let agent = bots::available_agent(detected, &s.store.enabled_agents, preferred_agent.as_deref())
                        .map(|agent| agent.id.clone())
                        .unwrap_or_default();
                    (agent, None, None)
                }
            };
            let bot = Bot {
                description: profile.description,
                instructions: profile.instructions.unwrap_or_default(),
                model,
                effort,
                workspace,
                ..Bot::new(profile.name, profile.avatar, agent, access)
            };
            anyhow::ensure!(e.shared().borrow().store.bot(&bot.id).is_none(), "bot ID is already in use");
            result = json!(bot.id);
            e.save_bot(bot, cx);
        }
        Action::ImportCloudBots { base_url, agents, workspace, .. } => {
            let bots = e.import_fastclaw_agents(&base_url, &agents, workspace, cx);
            result = json!(bots);
        }
        Action::SyncGrokBot { entry, workspace, .. } => {
            let bot = e.sync_grok_bot(&entry, workspace, cx);
            result = json!(bot);
        }
        Action::DeleteGrokBot { entry_id, .. } => {
            let _ = e.delete_grok_bot_by_entry(&entry_id, cx);
        }
        Action::EditBotProfile { id, profile } => {
            check_profile_id(&id)?;
            let mut bot = e.shared().borrow().store.bot(&id).filter(|b| b.device.is_none()).cloned().context("bot is gone")?;
            anyhow::ensure!(
                !bot.is_cloud(),
                if bot.is_grok_bot() {
                    "Grok Bots are managed in Settings → Integrations and cannot be edited here."
                } else {
                    "Cloud agents are managed on FastClaw and cannot be edited locally."
                }
            );
            bot.name = profile.name;
            bot.avatar = profile.avatar;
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
            let saved = bot.clone();
            e.save_bot(bot, cx);
            if set_model {
                e.sync_bot_chat_model(&saved, cx);
            }
            if set_access {
                e.sync_bot_chat_access(&saved, cx);
            }
        }
        Action::SaveBot { bot, memory } => {
            check_profile_id(&bot.id)?;
            anyhow::ensure!(bot.device.is_none(), "bot belongs to another device");
            let existing_is_grok = e
                .shared()
                .borrow()
                .store
                .bot(&bot.id)
                .is_some_and(|existing| existing.is_grok_bot());
            anyhow::ensure!(
                !bot.is_cloud()
                    && !e
                        .shared()
                        .borrow()
                        .store
                        .bot(&bot.id)
                        .is_some_and(|existing| existing.is_cloud()),
                if bot.is_grok_bot() || existing_is_grok {
                    "Grok Bots are managed in Settings → Integrations and cannot be edited here."
                } else {
                    "Cloud agents are managed on FastClaw and cannot be edited locally."
                }
            );
            if let Some((before, after)) = memory {
                edit_memory(&bot.id, &before, &after)?;
            }
            e.save_bot(bot, cx);
        }
        Action::DeleteBot(id) => {
            check_profile_id(&id)?;
            anyhow::ensure!(e.shared().borrow().store.bot(&id).is_some_and(|b| b.device.is_none()), "bot is gone");
            e.delete_bot(&id, cx);
        }
        Action::BotChat(id) => {
            check_profile_id(&id)?;
            result = json!(e.bot_chat(&id, cx).context("bot is gone")?);
        }
        Action::SaveGroup { group, workspace } => {
            check_profile_id(&group.id)?;
            {
                let shared = e.shared();
                let s = shared.borrow();
                anyhow::ensure!(
                    group.bots.iter().all(|id| s.store.bot(id).is_some_and(|b| b.device.is_none())),
                    "a bot in this group was removed"
                );
            }
            result = json!(e.save_group(group, workspace, cx));
        }
        Action::SendToGroup(id, message) => {
            check_chat(&e.shared().borrow(), id)?;
            result = json!(e.send_to_group(id, message, cx));
        }
        Action::StopGroup(id) => {
            check_chat(&e.shared().borrow(), id)?;
            e.stop_group(id, cx);
        }
        Action::Read(id) => {
            e.shared().borrow_mut().unread.remove(&id);
        }
        Action::LoadThread(id) => {
            e.load_remote_thread(id, cx);
        }
    }
    cx.notify();
    Ok(json!({"revision":*CLOCK.borrow(),"instance":*INSTANCE,"result":result}))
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
    #[serde(default)]
    pub bots: Vec<Bot>,
    #[serde(default)]
    pub groups: Vec<Group>,
    pub running: HashSet<u64>,
    #[serde(default)]
    pub member_turns: HashMap<u64, (String, usize)>,
    #[serde(default)]
    pub active_peer_exchanges: HashMap<u64, Vec<crate::bots::PeerExchange>>,
    #[serde(default)]
    pub group_queued: HashSet<u64>,
    #[serde(default)]
    pub cloud_running: HashSet<u64>,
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
    #[serde(default)]
    pub bots_unsupported: HashSet<String>,
    #[serde(default)]
    pub unloaded_remote: HashSet<u64>,
    #[serde(default)]
    pub loading_remote: HashSet<u64>,
    #[serde(default)]
    pub load_errors: HashMap<u64, String>,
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
        bots: s.store.bots.clone(),
        groups: s.store.groups.clone(),
        running: s.running.clone(),
        member_turns: s.member_turns.clone(),
        active_peer_exchanges: s.active_peer_exchanges.clone(),
        group_queued: s.active_group_queues(),
        cloud_running: s.active_cloud_turns(),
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
        bots_unsupported: crate::sync::bots_unsupported(),
        unloaded_remote: s.unloaded_remote.keys().copied().collect(),
        loading_remote: s.loading_remote.clone(),
        load_errors: s.load_errors.clone(),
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
            sidebar_tabs,
            sidebar_layout,
            sidebar_usage,
            theme,
            typography,
            machine,
            enabled_agents,
            remote_enabled_agents,
            agent_args,
            language,
            auto_archive_days,
            idle_compaction,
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
    let mut map = serde_json::Map::new();
    macro_rules! get {
        ($($field:ident),*) => {
            $(map.insert(stringify!($field).into(), json!(&s.$field));)*
        };
    }
    preference_fields!(get);
    Value::Object(map)
}

pub fn set_preferences(s: &mut Store, values: &Value) -> Result<()> {
    macro_rules! set { ($($field:ident),*) => { $(if let Some(v) = values.get(stringify!($field)) {
        s.$field = serde_json::from_value(v.clone())?;
    })* }; }
    preference_fields!(set);
    s.sidebar_tabs = s.sidebar_tabs.normalized();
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
        } else {
            // Bot chats and topics are created by the engine. A delayed
            // desktop edit cannot recreate a deleted one or supply its history.
            anyhow::ensure!(
                t.group.is_none() && t.bot.is_none() && t.member_of.is_none(),
                "the service owns bot and group chats"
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
    if prefs.get("enabled_agents").is_some() {
        e.configure_pending_bots(cx);
    }
    if prefs.get("auto_archive_days").is_some() {
        e.sweep_auto_archive(cx);
    }
    if prefs.get("idle_compaction").is_some() {
        e.sweep_idle_compaction(cx);
    }
    shared.borrow().store.save();
    if prefs.get("language").is_some() {
        crate::i18n::apply(crate::i18n::preference_from_setting(
            shared.borrow().store.language.clone(),
        ));
    }
    Ok(())
}

pub mod client {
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
        static BOTS_UNSUPPORTED: RefCell<HashSet<String>> = RefCell::default();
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
        action_result(act).map(drop)
    }
    pub fn record_ack(ack: &Value) -> Result<Value> {
        let instance = ack["instance"]
            .as_str()
            .context("missing core instance")?
            .to_string();
        let revision = ack["revision"].as_u64().context("missing core revision")?;
        ACK.with_borrow_mut(|(cur_instance, cur_rev)| {
            if *cur_instance != instance || revision > *cur_rev {
                *cur_instance = instance;
                *cur_rev = revision;
            }
        });
        Ok(ack.get("result").cloned().unwrap_or(Value::Null))
    }
    pub fn action_result(act: Action) -> Result<Value> {
        let ack = crate::device_cli::desktop_call("act", serde_json::to_value(act)?)?;
        record_ack(&ack)
    }
    pub fn current(s: &Snapshot) -> bool {
        ACK.with_borrow(|(instance, rev)| instance != &s.instance || *rev <= s.revision)
    }
    pub fn set_reach(map: HashMap<String, Reach>) {
        REACH.replace(map);
    }
    pub fn set_bots_unsupported(set: HashSet<String>) {
        BOTS_UNSUPPORTED.replace(set);
    }
    pub fn supports_bots(machine: &str) -> bool {
        BOTS_UNSUPPORTED.with_borrow(|set| !set.contains(machine))
    }
    pub fn reach(machine: &str) -> Reach {
        REACH.with_borrow(|m| m.get(machine).copied().unwrap_or(Reach::Unavailable))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildDecision {
    /// Use the running service as-is (exact match, or compatible newer release).
    Use,
    /// Running service is an older version with the same protocol:
    /// can defer replacement while it has active local work.
    UpgradeCompatible,
    /// Running service is an older version with an older protocol:
    /// must be replaced before this desktop can talk to it.
    UpgradeIncompatible,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingServiceUpgrade {
    pub running_version: String,
    pub target_version: String,
    pub pid: Option<u32>,
    pub server_managed: bool,
    pub switching: bool,
}


static PENDING_UPGRADE: Mutex<Option<PendingServiceUpgrade>> = Mutex::new(None);
static ATTACH_LOCK: Mutex<()> = Mutex::new(());

pub fn pending_upgrade() -> Option<PendingServiceUpgrade> {
    PENDING_UPGRADE.lock().unwrap().clone()
}

fn set_pending_upgrade(status: Option<PendingServiceUpgrade>) {
    *PENDING_UPGRADE.lock().unwrap() = status;
}

pub fn set_pending_upgrade_switching(switching: bool) {
    if let Some(pending) = PENDING_UPGRADE.lock().unwrap().as_mut() {
        pending.switching = switching;
    }
}

/// Inspect a full (non-delta) snapshot to determine whether any local work is
/// currently active. Used as a compatibility probe when attaching to an older
/// `codeany serve` whose `hello` payload does not report `local_idle`.
pub(crate) fn snapshot_is_local_idle(snapshot: &Snapshot) -> bool {
    let local_threads: HashSet<u64> = snapshot
        .threads
        .iter()
        .filter(|t| t.machine.is_none())
        .map(|t| t.id)
        .collect();
    !snapshot.running.iter().any(|id| local_threads.contains(id))
        && !snapshot
            .pending
            .iter()
            .any(|(id, q)| !q.is_empty() && local_threads.contains(id))
        && !snapshot
            .member_turns
            .keys()
            .any(|id| local_threads.contains(id))
        && !snapshot
            .active_peer_exchanges
            .iter()
            .any(|(id, list)| !list.is_empty() && local_threads.contains(id))
        && !snapshot
            .group_queued
            .iter()
            .any(|id| local_threads.contains(id))
        && !snapshot
            .cloud_running
            .iter()
            .any(|id| local_threads.contains(id))
        && !snapshot.background.iter().any(|(id, list)| {
            local_threads.contains(id) && list.iter().any(agl::protocol::BackgroundTask::running)
        })
        && !snapshot.tasks.iter().any(|task| {
            task.device.is_none() && task.last_status == crate::tasks::RunStatus::Running
        })
}

/// A package upgrade follows the service manager's normal restart path.
/// Equal-version preview builds may be unrelated, with active work in
/// either one. Only the same build can supply this desktop's sessions.
fn classify_running_build(info: &Value, current: &str, build: &str) -> Result<BuildDecision> {
    let version = info["version"].as_str().context("missing service version")?;
    let protocol = info["protocol"].as_u64().context("missing service protocol")?;
    let service = info["executable"].as_str().unwrap_or("the running CodeAny service");
    let order = semver::Version::parse(version)?.cmp_precedence(&semver::Version::parse(current)?);
    if order.is_gt() && protocol == PROTOCOL {
        // An older desktop can still use a newer protocol-compatible release.
        return Ok(BuildDecision::Use);
    }
    if order.is_gt() || protocol > PROTOCOL {
        bail!("A newer CodeAny background service is running ({version}, {service}). Open its matching desktop or update this app.");
    }
    if order.is_lt() {
        return Ok(if protocol == PROTOCOL {
            BuildDecision::UpgradeCompatible
        } else {
            BuildDecision::UpgradeIncompatible
        });
    }
    anyhow::ensure!(protocol == PROTOCOL && info["build"] == build,
        "A different build of CodeAny {version} is running at {service}. After its tasks finish, stop that background service and reopen this app.");
    Ok(BuildDecision::Use)
}

#[cfg(test)]
fn use_running_build(info: &Value, current: &str, build: &str) -> Result<bool> {
    Ok(matches!(
        classify_running_build(info, current, build)?,
        BuildDecision::Use
    ))
}

const ATTACH_TIMEOUT: Duration = Duration::from_secs(25);
const SERVICE_RETRY_DELAY: Duration = Duration::from_millis(1500);
const SERVICE_FALLBACK_DELAY: Duration = Duration::from_millis(2500);
const STALE_UPGRADE_GRACE: Duration = Duration::from_secs(4);
const HUNG_SERVICE_GRACE: Duration = Duration::from_secs(10);
const FRESH_START_GRACE: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceStart {
    Idle,
    /// Started via the OS service manager (LaunchAgent / systemd / Task Scheduler).
    Managed {
        started_at: std::time::Instant,
        retried: bool,
    },
    /// Spawned directly by this desktop process.
    Direct {
        started_at: std::time::Instant,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartAction {
    Wait,
    StartManaged,
    RetryManaged,
    FallbackDirect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HungAction {
    Wait,
    Recover(u32),
    NewerVersion(String),
}

fn hung_service_action(
    state: ServiceStart,
    held_for: Duration,
    owner: Option<(u32, Option<&str>)>,
    current_version: &str,
    already_recovered: &HashSet<u32>,
) -> HungAction {
    let Some((pid, version)) = owner else {
        return HungAction::Wait;
    };
    let version_order = version.and_then(|v| {
        Some(
            semver::Version::parse(v)
                .ok()?
                .cmp_precedence(&semver::Version::parse(current_version).ok()?),
        )
    });
    if version_order.is_some_and(|ord| ord.is_gt()) {
        if held_for >= HUNG_SERVICE_GRACE {
            return HungAction::NewerVersion(version.unwrap_or_default().to_string());
        }
        return HungAction::Wait;
    }
    if already_recovered.contains(&pid) {
        return HungAction::Wait;
    }
    let grace = if version_order.is_some_and(|ord| ord.is_lt()) {
        STALE_UPGRADE_GRACE
    } else if matches!(state, ServiceStart::Managed { .. } | ServiceStart::Direct { .. }) {
        FRESH_START_GRACE
    } else {
        HUNG_SERVICE_GRACE
    };
    if held_for >= grace {
        HungAction::Recover(pid)
    } else {
        HungAction::Wait
    }
}

fn next_start_action(
    state: ServiceStart,
    lock_free: bool,
    now: std::time::Instant,
) -> StartAction {
    if !lock_free {
        return StartAction::Wait;
    }
    match state {
        ServiceStart::Idle => StartAction::StartManaged,
        ServiceStart::Managed {
            started_at,
            retried,
        } => {
            let elapsed = now.saturating_duration_since(started_at);
            if !retried && elapsed >= SERVICE_RETRY_DELAY {
                StartAction::RetryManaged
            } else if retried && elapsed >= SERVICE_FALLBACK_DELAY {
                StartAction::FallbackDirect
            } else {
                StartAction::Wait
            }
        }
        ServiceStart::Direct { .. } => StartAction::Wait,
    }
}

fn spawn_serve_directly() -> Result<std::process::Child> {
    use std::process::Stdio;
    let log = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(crate::paths::home().join("serve.log"))?;
    let exe = std::env::current_exe()?;
    Ok(crate::command(exe)
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?)
}

pub fn attach() -> Result<()> {
    attach_inner(true)
}

/// Complete a previously deferred service upgrade once the running older
/// service is confirmed locally idle. If new local work arrived in the
/// meantime, leaves the service running and returns `Ok(())`.
pub fn complete_pending_upgrade() -> Result<()> {
    let _guard = ATTACH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Ok((endpoint, info)) = crate::device_cli::desktop_hello()
        && matches!(
            classify_running_build(&info, env!("CARGO_PKG_VERSION"), BUILD_ID)?,
            BuildDecision::UpgradeCompatible
        )
    {
        let idle = probe_running_local_idle(&endpoint, &info);
        if idle == Some(false) {
            set_pending_upgrade_switching(false);
            return Ok(());
        }
    }
    set_pending_upgrade_switching(true);
    let result = attach_locked(false);
    if result.is_err() {
        set_pending_upgrade_switching(false);
    }
    result
}

/// Immediately replace a running older service without waiting for local tasks
/// to finish (invoked when the user explicitly clicks "Restart Now").
pub fn force_upgrade_service() -> Result<()> {
    let _guard = ATTACH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_pending_upgrade_switching(true);
    let result = attach_locked(false);
    if result.is_err() {
        set_pending_upgrade_switching(false);
    }
    result
}

fn probe_running_local_idle(
    endpoint: &crate::device_cli::Socket,
    info: &Value,
) -> Option<bool> {
    if let Some(idle) = info["local_idle"].as_bool() {
        return Some(idle);
    }
    // Older `codeany serve` builds do not include `local_idle` in `hello`.
    // Fetch one full snapshot: this both verifies Snapshot deserialization
    // compatibility and checks whether local work is active.
    let value = endpoint.desktop_call("snapshot", json!({})).ok()?;
    let snapshot: Snapshot = serde_json::from_value(value).ok()?;
    Some(snapshot_is_local_idle(&snapshot))
}

fn attach_inner(allow_defer: bool) -> Result<()> {
    let _guard = ATTACH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    attach_locked(allow_defer)
}

fn attach_locked(allow_defer: bool) -> Result<()> {
    use std::time::Instant;
    CLIENT.store(true, Ordering::Release);
    let mut deadline = Instant::now() + ATTACH_TIMEOUT;
    let mut state = ServiceStart::Idle;
    let mut child: Option<std::process::Child> = None;
    let mut lock_held_since: Option<Instant> = None;
    let mut recovered_pids: HashSet<u32> = HashSet::new();
    loop {
        if let Some(process) = child.as_mut()
            && let Some(status) = process.try_wait()?
        {
            bail!(
                "CodeAny service exited with {status}. See {}",
                crate::paths::home().join("serve.log").display()
            );
        }
        if let Ok((endpoint, info)) = crate::device_cli::desktop_hello() {
            match classify_running_build(&info, env!("CARGO_PKG_VERSION"), BUILD_ID)? {
                BuildDecision::Use => {
                    set_pending_upgrade(None);
                    crate::device_cli::use_desktop_endpoint(endpoint);
                    if let Some(mut child) = child.take() {
                        std::thread::spawn(move || {
                            let _ = child.wait();
                        });
                    }
                    return Ok(());
                }
                BuildDecision::UpgradeCompatible if allow_defer && matches!(state, ServiceStart::Idle) => {
                    if probe_running_local_idle(&endpoint, &info) == Some(false) {
                        let running_version = info["version"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        let pid = info["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
                        let exe = std::env::current_exe().ok();
                        let server_managed = endpoint
                            .desktop_call(
                                "defer_restart",
                                json!({
                                    "executable": exe,
                                    "version": env!("CARGO_PKG_VERSION"),
                                    "build": BUILD_ID,
                                }),
                            )
                            .is_ok();
                        eprintln!(
                            "codeany: background service v{running_version} has active local tasks; deferring upgrade to v{} (server_managed={server_managed})",
                            env!("CARGO_PKG_VERSION")
                        );
                        set_pending_upgrade(Some(PendingServiceUpgrade {
                            running_version,
                            target_version: env!("CARGO_PKG_VERSION").to_string(),
                            pid,
                            server_managed,
                            switching: false,
                        }));
                        crate::device_cli::use_desktop_endpoint(endpoint);
                        if let Some(mut child) = child.take() {
                            std::thread::spawn(move || {
                                let _ = child.wait();
                            });
                        }
                        return Ok(());
                    }
                }
                BuildDecision::UpgradeCompatible | BuildDecision::UpgradeIncompatible => {}
            }
            if matches!(state, ServiceStart::Idle) {
                let pid = info["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
                endpoint.stop_core_with_pid(pid)?;
                // Give the replacement service its own full startup budget after
                // waiting for the older service to drain and exit.
                lock_held_since = None;
                deadline = Instant::now() + ATTACH_TIMEOUT;
            }
        }
        let now = Instant::now();
        let should_probe_lock = match state {
            ServiceStart::Idle => true,
            ServiceStart::Managed {
                started_at,
                retried,
            } => {
                let threshold = if retried {
                    SERVICE_FALLBACK_DELAY
                } else {
                    SERVICE_RETRY_DELAY
                };
                now.saturating_duration_since(started_at) >= threshold
            }
            ServiceStart::Direct { started_at } => {
                now.saturating_duration_since(started_at) >= FRESH_START_GRACE
            }
        };
        if should_probe_lock {
            if let Ok(lock) = crate::serve::lock() {
                drop(lock);
                lock_held_since = None;
                match next_start_action(state, true, now) {
                    StartAction::StartManaged => match crate::service::start_for_desktop() {
                        Ok(true) => {
                            state = ServiceStart::Managed {
                                started_at: Instant::now(),
                                retried: false,
                            };
                            continue;
                        }
                        Ok(false) => {
                            child = Some(spawn_serve_directly()?);
                            state = ServiceStart::Direct {
                                started_at: Instant::now(),
                            };
                        }
                        Err(err) => {
                            eprintln!(
                                "codeany: could not start the login service: {err:#}; starting CodeAny directly"
                            );
                            child = Some(spawn_serve_directly()?);
                            state = ServiceStart::Direct {
                                started_at: Instant::now(),
                            };
                        }
                    },
                    StartAction::RetryManaged => match crate::service::start_for_desktop() {
                        Ok(true) => {
                            state = ServiceStart::Managed {
                                started_at: Instant::now(),
                                retried: true,
                            };
                            continue;
                        }
                        Ok(false) => {
                            child = Some(spawn_serve_directly()?);
                            state = ServiceStart::Direct {
                                started_at: Instant::now(),
                            };
                        }
                        Err(err) => {
                            eprintln!(
                                "codeany: could not restart the login service: {err:#}; starting CodeAny directly"
                            );
                            child = Some(spawn_serve_directly()?);
                            state = ServiceStart::Direct {
                                started_at: Instant::now(),
                            };
                        }
                    },
                    StartAction::FallbackDirect => {
                        eprintln!(
                            "codeany: login service did not start; starting CodeAny directly"
                        );
                        child = Some(spawn_serve_directly()?);
                        state = ServiceStart::Direct {
                            started_at: Instant::now(),
                        };
                    }
                    StartAction::Wait => {}
                }
            } else {
                // `engine.lock` is held, yet `desktop_hello()` did not respond.
                // Anchor the wait time to when we started a managed/direct service
                // (or when we first saw an existing lock holder).
                let anchor = match state {
                    ServiceStart::Managed { started_at, .. }
                    | ServiceStart::Direct { started_at } => started_at,
                    ServiceStart::Idle => now,
                };
                let held_since = *lock_held_since.get_or_insert(anchor);
                let held_for = now.saturating_duration_since(held_since);
                let owner = crate::serve::recorded_owner();
                let owner_ref = owner.as_ref().map(|(pid, v)| (*pid, v.as_deref()));
                match hung_service_action(
                    state,
                    held_for,
                    owner_ref,
                    env!("CARGO_PKG_VERSION"),
                    &recovered_pids,
                ) {
                    HungAction::Recover(pid) => {
                        recovered_pids.insert(pid);
                        eprintln!(
                            "codeany: background service pid {pid} is unresponsive while holding engine.lock; recovering"
                        );
                        match crate::device_cli::terminate_service_pid(pid, None) {
                            Ok(()) => {
                                state = ServiceStart::Idle;
                                lock_held_since = None;
                                deadline = Instant::now() + ATTACH_TIMEOUT;
                                continue;
                            }
                            Err(err) => {
                                eprintln!(
                                    "codeany: could not terminate unresponsive service pid {pid}: {err:#}"
                                );
                            }
                        }
                    }
                    HungAction::NewerVersion(version) => {
                        bail!(
                            "A newer CodeAny background service is running ({version}). Open its matching desktop or update this app."
                        );
                    }
                    HungAction::Wait => {}
                }
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "could not connect to the CodeAny background service in {} (see {})",
                crate::paths::home().display(),
                crate::paths::home().join("serve.log").display()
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
    fn desktop_only_attaches_to_its_matching_build_and_protocol() {
        let mut hello = json!({"version":"0.1.21", "protocol":PROTOCOL, "build":"new", "executable":"/old/codeany"});
        assert!(use_running_build(&hello, "0.1.21", "new").unwrap());
        for previous in [json!("old"), Value::Null] {
            hello["build"] = previous;
            let error = use_running_build(&hello, "0.1.21", "new").unwrap_err().to_string();
            assert!(error.contains("/old/codeany") && error.contains("tasks finish"));
        }
        hello["build"] = json!("new");
        hello["protocol"] = json!(0);
        assert!(use_running_build(&hello, "0.1.21", "new").is_err());
    }

    #[test]
    fn only_an_older_package_can_be_restarted_for_an_upgrade() {
        let hello = json!({"version":"1.0.0-beta.2", "protocol":PROTOCOL});
        assert!(!use_running_build(&hello, "1.0.0", "new").unwrap());
        assert!(use_running_build(&hello, "1.0.0-beta.1", "old").unwrap());
        assert!(use_running_build(&json!({"version":"0.9.0", "protocol":PROTOCOL+1}), "1.0.0", "new").is_err());
    }

    #[test]
    fn attach_retries_managed_service_and_falls_back_when_lock_stays_free() {
        let t0 = std::time::Instant::now();
        assert_eq!(next_start_action(ServiceStart::Idle, false, t0), StartAction::Wait);
        assert_eq!(next_start_action(ServiceStart::Idle, true, t0), StartAction::StartManaged);

        let managed = ServiceStart::Managed { started_at: t0, retried: false };
        assert_eq!(next_start_action(managed, true, t0 + Duration::from_millis(500)), StartAction::Wait);
        // Once the service holds engine.lock, never retry or double-spawn.
        assert_eq!(next_start_action(managed, false, t0 + SERVICE_RETRY_DELAY), StartAction::Wait);
        // If engine.lock is still free past the retry delay, retry the managed service.
        assert_eq!(next_start_action(managed, true, t0 + SERVICE_RETRY_DELAY), StartAction::RetryManaged);

        let retried = ServiceStart::Managed { started_at: t0 + SERVICE_RETRY_DELAY, retried: true };
        assert_eq!(
            next_start_action(retried, true, t0 + SERVICE_RETRY_DELAY + Duration::from_millis(500)),
            StartAction::Wait
        );
        assert_eq!(
            next_start_action(retried, false, t0 + SERVICE_RETRY_DELAY + SERVICE_FALLBACK_DELAY),
            StartAction::Wait
        );
        assert_eq!(
            next_start_action(retried, true, t0 + SERVICE_RETRY_DELAY + SERVICE_FALLBACK_DELAY),
            StartAction::FallbackDirect
        );
        assert_eq!(
            next_start_action(ServiceStart::Direct { started_at: t0 }, true, t0 + Duration::from_secs(60)),
            StartAction::Wait
        );
    }

    #[test]
    fn hung_service_recovery_handles_older_same_and_newer_versions() {
        let t0 = std::time::Instant::now();
        let mut recovered = HashSet::new();

        // Older version holding the lock without answering hello recovers after STALE_UPGRADE_GRACE.
        assert_eq!(
            hung_service_action(
                ServiceStart::Idle,
                STALE_UPGRADE_GRACE - Duration::from_millis(100),
                Some((77062, Some("0.1.26"))),
                "0.1.28",
                &recovered,
            ),
            HungAction::Wait
        );
        assert_eq!(
            hung_service_action(
                ServiceStart::Idle,
                STALE_UPGRADE_GRACE,
                Some((77062, Some("0.1.26"))),
                "0.1.28",
                &recovered,
            ),
            HungAction::Recover(77062)
        );

        // Once recovered, never attempt to kill the same PID twice.
        recovered.insert(77062);
        assert_eq!(
            hung_service_action(
                ServiceStart::Idle,
                Duration::from_secs(60),
                Some((77062, Some("0.1.26"))),
                "0.1.28",
                &recovered,
            ),
            HungAction::Wait
        );

        // Same version gets HUNG_SERVICE_GRACE when Idle, FRESH_START_GRACE when freshly started.
        assert_eq!(
            hung_service_action(
                ServiceStart::Idle,
                STALE_UPGRADE_GRACE,
                Some((88001, Some("0.1.28"))),
                "0.1.28",
                &recovered,
            ),
            HungAction::Wait
        );
        assert_eq!(
            hung_service_action(
                ServiceStart::Idle,
                HUNG_SERVICE_GRACE,
                Some((88001, Some("0.1.28"))),
                "0.1.28",
                &recovered,
            ),
            HungAction::Recover(88001)
        );
        assert_eq!(
            hung_service_action(
                ServiceStart::Managed { started_at: t0, retried: false },
                HUNG_SERVICE_GRACE,
                Some((88002, Some("0.1.28"))),
                "0.1.28",
                &recovered,
            ),
            HungAction::Wait
        );
        assert_eq!(
            hung_service_action(
                ServiceStart::Managed { started_at: t0, retried: false },
                FRESH_START_GRACE,
                Some((88002, Some("0.1.28"))),
                "0.1.28",
                &recovered,
            ),
            HungAction::Recover(88002)
        );

        // Newer version is NEVER killed.
        assert_eq!(
            hung_service_action(
                ServiceStart::Idle,
                HUNG_SERVICE_GRACE,
                Some((99001, Some("0.2.0"))),
                "0.1.28",
                &recovered,
            ),
            HungAction::NewerVersion("0.2.0".into())
        );
    }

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
        assert!(store.sidebar_usage);
        let t = Thread::new(None, "codex".into(), "ask".into());
        store.threads.push(t);
        set_preferences(
            &mut store,
            &json!({"theme":"daylight","sidebar_tabs":{"projects":false,"chats":false,"bots":false,"terminal":false},"sidebar_layout":"left","sidebar_usage":false,"threads":[],"tasks":[]}),
        )
        .unwrap();
        assert_eq!(store.theme.as_deref(), Some("daylight"));
        assert!(store.sidebar_tabs.projects && !store.sidebar_tabs.chats && !store.sidebar_tabs.bots && !store.sidebar_tabs.terminal);
        assert_eq!(store.sidebar_layout, crate::threads::SidebarLayout::Left);
        assert!(!store.sidebar_usage);
        assert_eq!(store.threads.len(), 1);
        let fields = preferences(&store);
        assert!(fields.get("threads").is_none());
        assert!(fields.get("tasks").is_none());
        assert!(fields.get("bots").is_none());
        assert!(fields.get("groups").is_none());
    }

    #[test]
    fn chat_metadata_survives_an_unchanged_transcript_delta() {
        let mut thread = Thread::new(None, String::new(), "ask".into());
        thread.group = Some(bots::Chat::default());
        let mut history = DesktopHistory::default();
        history.thread(&thread, false);
        thread
            .group
            .as_mut()
            .unwrap()
            .messages
            .push(bots::GroupMessage::user("hello".into(), Vec::new()));
        let (record, _) = history.thread(&thread, true);
        assert!(record.items.is_empty());
        assert_eq!(record.group.unwrap().messages[0].text, "hello");
    }

    #[test]
    fn classify_running_build_distinguishes_compatible_and_incompatible_upgrades() {
        let same_proto = json!({"version":"0.1.33", "protocol":PROTOCOL, "build":"old"});
        assert_eq!(
            classify_running_build(&same_proto, "0.1.34", "new").unwrap(),
            BuildDecision::UpgradeCompatible
        );

        let old_proto = json!({"version":"0.1.33", "protocol":0, "build":"old"});
        assert_eq!(
            classify_running_build(&old_proto, "0.1.34", "new").unwrap(),
            BuildDecision::UpgradeIncompatible
        );

        let newer_compatible = json!({"version":"0.1.35", "protocol":PROTOCOL, "build":"newer"});
        assert_eq!(
            classify_running_build(&newer_compatible, "0.1.34", "cur").unwrap(),
            BuildDecision::Use
        );

        let exact = json!({"version":"0.1.34", "protocol":PROTOCOL, "build":"cur"});
        assert_eq!(
            classify_running_build(&exact, "0.1.34", "cur").unwrap(),
            BuildDecision::Use
        );
    }

    #[test]
    fn snapshot_is_local_idle_ignores_remote_work_and_catches_local_work() {
        let mut store = Store::default();
        let local = Thread::new(None, "codex".into(), "ask".into());
        let local_id = local.id;
        let mut remote = Thread::new(None, "codex".into(), "ask".into());
        remote.machine = Some("mbp".into());
        let remote_id = remote.id;
        store.threads.push(local);
        store.threads.push(remote);

        let mut shared = Shared::new(store);
        let mut history = DesktopHistory::default();

        // Running remote thread does not block local idle.
        shared.running.insert(remote_id);
        let snap: Snapshot = serde_json::from_value(
            snapshot(&shared, &json!({}), &mut history).unwrap(),
        )
        .unwrap();
        assert!(snapshot_is_local_idle(&snap));

        // Running local thread marks service busy.
        shared.running.insert(local_id);
        let snap: Snapshot = serde_json::from_value(
            snapshot(&shared, &json!({}), &mut history).unwrap(),
        )
        .unwrap();
        assert!(!snapshot_is_local_idle(&snap));
        shared.running.remove(&local_id);

        // Local running scheduled task marks service busy, remote one does not.
        let mut remote_task = crate::tasks::ScheduledTask::new(
            "remote".into(),
            "ping".into(),
            crate::tasks::Schedule::every(300),
            crate::tasks::Target::NewThread,
            crate::tasks::RunContext::default(),
        );
        remote_task.device = Some("mbp".into());
        remote_task.last_status = crate::tasks::RunStatus::Running;
        shared.store.tasks.push(remote_task);
        let snap: Snapshot = serde_json::from_value(
            snapshot(&shared, &json!({}), &mut history).unwrap(),
        )
        .unwrap();
        assert!(snapshot_is_local_idle(&snap));

        let mut local_task = crate::tasks::ScheduledTask::new(
            "local".into(),
            "ping".into(),
            crate::tasks::Schedule::every(300),
            crate::tasks::Target::NewThread,
            crate::tasks::RunContext::default(),
        );
        local_task.last_status = crate::tasks::RunStatus::Running;
        shared.store.tasks.push(local_task);
        let snap: Snapshot = serde_json::from_value(
            snapshot(&shared, &json!({}), &mut history).unwrap(),
        )
        .unwrap();
        assert!(!snapshot_is_local_idle(&snap));
        shared.store.tasks.clear();

        // Local bot member turns, sequential group queues, and cloud bot turns
        // all block deferred service upgrades until finished.
        shared.member_turns.insert(local_id, ("turn-1".into(), 0));
        let snap: Snapshot = serde_json::from_value(
            snapshot(&shared, &json!({}), &mut history).unwrap(),
        )
        .unwrap();
        assert!(!shared.is_idle());
        assert!(!snapshot_is_local_idle(&snap));
        shared.member_turns.remove(&local_id);

        shared.client_group_queued.insert(local_id);
        assert!(!shared.is_idle());
        shared.client_group_queued.remove(&local_id);

        shared.client_cloud_running.insert(local_id);
        assert!(!shared.is_idle());
        shared.client_cloud_running.remove(&local_id);

        // Remote group/cloud states never block local idle.
        shared.client_group_queued.insert(remote_id);
        shared.client_cloud_running.insert(remote_id);
        assert!(shared.is_idle());
    }
}
