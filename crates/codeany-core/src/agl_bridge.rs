//! Coding agents through agl's daemon protocol.
//!
//! CodeAny runs an agl daemon inside its own process, on a tokio runtime, and
//! talks to it over the daemon's local WebSocket API: the same protocol it
//! speaks to the daemon of another of the user's machines through a nex
//! stream (see [`crate::remote`]). One [`Backend`] is one such connection,
//! kept up across drops; [`backend`] hands out the one for a machine, `None`
//! being this one.
//!
//! GPUI runs its own executor, so every call here returns a future that runs
//! on the tokio runtime and can be awaited from any executor.

use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use agl::protocol::{AgentEvent, AgentInfo, EventEnvelope, WireMsg};
pub use agl::session::SessionMeta;
use anyhow::{Context as _, Result, anyhow, bail};
use futures::{
    SinkExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;

/// How long a call waits for a dropped connection to come back.
const CONNECT_WAIT: Duration = Duration::from_secs(20);
/// A server reached over SSH may be installing its agent service first.
const SSH_CONNECT_WAIT: Duration = Duration::from_secs(240);
/// Listing agents probes every CLI; listing models may start one.
const CALL_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_BACKOFF: Duration = Duration::from_secs(15);

/// One model an agent can run, as agl lists it.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default)]
    pub default: bool,
}

pub struct SessionOptions {
    pub agent: String,
    pub cwd: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub access: String,
    pub resume: Option<String>,
    /// Appended to the agent's launch arguments (Settings → Agents); only
    /// for this machine's agl, which alone accepts them.
    pub extra_args: Vec<String>,
    /// Keep no native conversation on disk (only sent when the agent supports
    /// agl's `ephemeral` feature, e.g. connection tests).
    pub ephemeral: bool,
}

/// The agent each copy made in Settings → Agents is a copy of, by the
/// copy's id: kept beside agl's configuration, as a copy's id (`agt_…`)
/// says nothing of it. Loaded on first use.
static AGENT_COPIES: std::sync::RwLock<Option<HashMap<String, String>>> = std::sync::RwLock::new(None);

fn agent_copies_file() -> std::path::PathBuf {
    crate::paths::home().join("agent-copies.json")
}

fn load_agent_copies() -> Result<HashMap<String, String>> {
    match std::fs::read(agent_copies_file()) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(err) => Err(err.into()),
    }
}

/// Called under CONFIG_WRITE after the corresponding agent configuration is saved.
fn update_agent_copy(agent: &str, source: Option<&str>) -> Result<()> {
    let mut copies = load_agent_copies()?;
    match source {
        Some(source) => {
            let base = base_among(&copies, source);
            copies.insert(agent.to_owned(), base);
        }
        None if copies.remove(agent).is_none() => return Ok(()),
        None => {}
    }
    crate::peer::write_secret(&agent_copies_file(), &copies)?;
    *AGENT_COPIES.write().unwrap() = Some(copies);
    Ok(())
}

/// Refresh the icon lookup when the service reports a new local agent list.
pub fn invalidate_agent_copies() {
    *AGENT_COPIES.write().unwrap() = None;
}

/// Resolve the built-in logo and launch defaults of a locally copied agent.
pub fn agent_base(agent: &str) -> String {
    if !agent.starts_with("agt_") {
        return agent.split_once("-profile-").map_or(agent, |(base, _)| base).to_owned();
    }
    if let Some(copies) = AGENT_COPIES.read().unwrap().as_ref() {
        return base_among(copies, agent);
    }
    let mut copies = AGENT_COPIES.write().unwrap();
    base_among(copies.get_or_insert_with(|| load_agent_copies().unwrap_or_default()), agent)
}

/// [`agent_base`] with `copies` noted: a copy noted there, or one named as
/// copies were before (`<agent>-profile-<uuid>`), else the agent itself.
fn base_among(copies: &HashMap<String, String>, agent: &str) -> String {
    if let Some((base, _)) = agent.split_once("-profile-") {
        return base.to_string();
    }
    copies.get(agent).cloned().unwrap_or_else(|| agent.to_string())
}

/// The executable chosen for an agent on this machine, if any. It is kept
/// as agl's `custom_agents` entry of the same id: the built-in definition
/// (arguments, environment, protocol) with only its command replaced. An
/// entry that only adds environment keeps the agent's own command name.
pub fn agent_command(agent: &str) -> Option<String> {
    let cfg = agl::config::Config::load().ok()?;
    let entry = cfg.custom_agents.iter().find(|c| c.id == agent)?;
    let own = builtin_agent(agent).is_some_and(|d| d.commands.contains(&entry.command));
    (!own).then(|| entry.command.clone())
}

/// Variables set for an agent on this machine, beyond its built-in ones.
pub fn agent_env(agent: &str) -> Vec<(String, String)> {
    let Ok(cfg) = agl::config::Config::load() else { return Vec::new() };
    let Some(entry) = cfg.custom_agents.iter().find(|c| c.id == agent) else { return Vec::new() };
    let builtin = builtin_agent(&agent_base(agent)).map(|d| d.env).unwrap_or_default();
    let mut env: Vec<(String, String)> = entry
        .env
        .iter()
        .filter(|(k, v)| !builtin.iter().any(|(bk, bv)| bk == *k && bv == *v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    env.sort();
    env
}

/// Whether an agent's executable and environment can be chosen here: they
/// live in an agl `custom_agents` entry, which must keep how the agent is
/// driven. An agl from before its one-shot agents (Cursor, Pi) could be
/// moved reads such an entry as ACP, so those stay as found there.
pub fn agent_command_editable(agent: &str) -> bool {
    let Some(def) = builtin_agent(agent) else { return true };
    let probe = agl::config::CustomAgent {
        id: def.id.clone(),
        name: None,
        command: String::new(),
        args: Vec::new(),
        protocol: protocol_name(def.protocol).into(),
        env: Default::default(),
        icon: None,
    };
    let cfg = agl::config::Config { custom_agents: vec![probe], ..agl::config::Config::default() };
    agl::agents::registry(&cfg).iter().any(|d| d.id == def.id && d.protocol == def.protocol)
}

/// A protocol's name in a `custom_agents` entry.
pub fn protocol_name(protocol: agl::agents::Protocol) -> &'static str {
    use agl::agents::Protocol;
    match protocol {
        Protocol::Claude => "claude",
        Protocol::Codex => "codex",
        Protocol::Acp => "acp",
        Protocol::Cursor => "cursor",
        Protocol::Pi => "pi",
    }
}

pub fn parse_protocol(name: &str) -> Option<agl::agents::Protocol> {
    use agl::agents::Protocol;
    match name {
        "claude" => Some(Protocol::Claude),
        "codex" => Some(Protocol::Codex),
        "acp" => Some(Protocol::Acp),
        "cursor" => Some(Protocol::Cursor),
        "pi" => Some(Protocol::Pi),
        _ => None,
    }
}

/// Editable configuration for one agent on a machine (local or remote).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct AgentConfigSnapshot {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub custom_command: bool,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_true")]
    pub editable: bool,
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub builtin: bool,
}

fn default_true() -> bool {
    true
}

/// Snapshot of an agent's local configuration (without `args`, which live in `Store`).
pub fn local_agent_config(agent: &str, args: Vec<String>) -> AgentConfigSnapshot {
    let command = agent_command(agent);
    let custom_command = command.is_some();
    AgentConfigSnapshot {
        command,
        custom_command,
        env: agent_env(agent),
        args,
        editable: agent_command_editable(agent),
        base: agent_base(agent),
        builtin: builtin_agent_ids().contains(agent),
    }
}

/// Read an agent's editable configuration on `machine` (`None` = this device).
pub fn agent_config_on(
    machine: Option<String>,
    agent: String,
) -> impl Future<Output = Result<AgentConfigSnapshot>> + Send + 'static {
    spawn(async move {
        match machine {
            None => {
                let args = crate::db::Db::open(&crate::paths::database())
                    .ok()
                    .and_then(|db| db.setting::<HashMap<String, Vec<String>>>("agent_args"))
                    .and_then(|mut map| map.remove(&agent))
                    .unwrap_or_default();
                Ok(local_agent_config(&agent, args))
            }
            Some(machine) => {
                let reply = backend_for(Some(&machine), crate::sync::SERVICE)
                    .call("agents.config_get", json!({ "agent": agent }))
                    .await?;
                Ok(serde_json::from_value(reply)?)
            }
        }
    })
}

/// Save an agent's executable, environment, name, protocol, and extra arguments
/// on `machine` (`None` = this device).
#[allow(clippy::too_many_arguments)]
pub fn set_agent_launch_on(
    machine: Option<String>,
    agent: String,
    source: Option<String>,
    new_protocol: Option<agl::agents::Protocol>,
    name: String,
    command: Option<String>,
    env: Vec<(String, String)>,
    args: Vec<String>,
    set_launch: bool,
) -> impl Future<Output = Result<()>> + Send + 'static {
    spawn(async move {
        match machine {
            None => {
                if set_launch {
                    set_agent_launch(agent, source, new_protocol, name, command, env).await?;
                }
                Ok(())
            }
            Some(machine) => {
                let proto = new_protocol.map(protocol_name);
                backend_for(Some(&machine), crate::sync::SERVICE)
                    .call(
                        "agents.launch_set",
                        json!({
                            "agent": agent,
                            "source": source,
                            "new_protocol": proto,
                            "name": name,
                            "command": command,
                            "env": env,
                            "args": args,
                            "set_launch": set_launch,
                        }),
                    )
                    .await?;
                Ok(())
            }
        }
    })
}

/// Delete a custom or duplicated agent on `machine` (`None` = this device).
pub fn delete_agent_on(
    machine: Option<String>,
    agent: String,
) -> impl Future<Output = Result<()>> + Send + 'static {
    spawn(async move {
        match machine {
            None => delete_agent(agent).await,
            Some(machine) => {
                backend_for(Some(&machine), crate::sync::SERVICE)
                    .call("agents.delete", json!({ "agent": agent }))
                    .await?;
                Ok(())
            }
        }
    })
}

/// Reload agent homes and shell PATH on `machine` (`None` = this device).
pub async fn reload_environment_on(machine: Option<String>) {
    match machine {
        None => reload_environment().await,
        Some(machine) => {
            if backend_for(Some(&machine), crate::sync::SERVICE)
                .call("agents.reload_env", json!({}))
                .await
                .is_err()
            {
                let _ = backend(Some(&machine)).call("env.reload", json!({})).await;
            }
        }
    }
}

/// What an update check found for one agent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentUpdate {
    /// The newest published version, when agl knows where to look.
    pub latest: Option<String>,
    /// The installed version is older than `latest`.
    pub available: bool,
}

pub fn builtin_agent_ids() -> &'static std::collections::HashSet<String> {
    static IDS: std::sync::OnceLock<std::collections::HashSet<String>> = std::sync::OnceLock::new();
    IDS.get_or_init(|| {
        agl::agents::registry(&agl::config::Config::default()).into_iter().map(|agent| agent.id).collect()
    })
}

fn builtin_agent(agent: &str) -> Option<agl::agents::AgentDef> {
    agl::agents::registry(&agl::config::Config::default()).into_iter().find(|d| d.id == agent)
}

/// The protocol an agent runs on this machine (built-in, copied, or custom).
pub fn agent_protocol(agent: &str) -> Option<agl::agents::Protocol> {
    let cfg = agl::config::Config::load().unwrap_or_default();
    agl::agents::find_def(&cfg, agent)
        .or_else(|| builtin_agent(&agent_base(agent)))
        .map(|def| def.protocol)
}

static CONFIG_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Choose an agent's executable (`None` or blank: look it up on the PATH)
/// and the variables its processes start with, on this machine; agl then
/// re-reads its configuration. Both live in agl's `custom_agents` entry.
pub fn set_agent_launch(
    agent: String,
    source: Option<String>,
    new_protocol: Option<agl::agents::Protocol>,
    name: String,
    command: Option<String>,
    env: Vec<(String, String)>,
) -> impl Future<Output = Result<()>> + Send + 'static {
    spawn(async move {
        let command = command
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .map(|c| match c.strip_prefix("~/") {
                Some(rest) => std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rest).to_string_lossy().into_owned(),
                None => c,
            });
        {
            let _write = CONFIG_WRITE.lock().unwrap();
            let mut cfg = agl::config::Config::load()?;
            if let Some(protocol) = new_protocol {
                let command = command.ok_or_else(|| anyhow!("an executable is required"))?;
                store_agent_entry(&mut cfg, agl::config::CustomAgent {
                    id: agent.clone(),
                    name: Some(name),
                    command,
                    args: Vec::new(),
                    protocol: protocol_name(protocol).into(),
                    env: env.into_iter().collect(),
                    icon: None,
                });
            } else {
                update_agent_launch(&mut cfg, agent.clone(), source.as_deref(), name, command, env)?;
            }
            cfg.save()?;
            if let Some(source) = &source {
                update_agent_copy(&agent, Some(source))?;
            }
        }
        backend(None).call("env.reload", json!({})).await?;
        Ok(())
    })
}

pub fn delete_agent(agent: String) -> impl Future<Output = Result<()>> + Send + 'static {
    spawn(async move {
        if builtin_agent_ids().contains(&agent) {
            bail!("cannot delete a built-in agent");
        }
        {
            let _write = CONFIG_WRITE.lock().unwrap();
            let mut cfg = agl::config::Config::load()?;
            cfg.custom_agents.retain(|entry| entry.id != agent);
            cfg.save()?;
            update_agent_copy(&agent, None)?;
        }
        backend(None).call("env.reload", json!({})).await?;
        Ok(())
    })
}

/// Look at this machine again after an agent CLI was installed, updated or
/// removed: agl re-reads the PATH a new terminal would get.
pub async fn reload_environment() {
    sync_agent_homes();
    let _ = backend(None).call("env.reload", json!({})).await;
}

fn update_agent_launch(
    cfg: &mut agl::config::Config,
    agent: String,
    source: Option<&str>,
    name: String,
    command: Option<String>,
    env: Vec<(String, String)>,
) -> Result<()> {
    let base_id = source.unwrap_or(&agent);
    let builtin = builtin_agent(base_id);
    let def = agl::agents::find_def(cfg, base_id).ok_or_else(|| anyhow!("unknown agent {base_id}"))?;
    let default_def = builtin.as_ref().unwrap_or(&def);
    let default_env = builtin_agent(&agent_base(base_id)).map(|def| def.env).unwrap_or_default();
    let icon = cfg.custom_agents.iter().find(|c| c.id == base_id).and_then(|c| c.icon.clone());
    let command_override = command.is_some();
    let needs_entry = source.is_some() || builtin.is_none() || command_override
        || !env.is_empty() || name != default_def.name || icon.is_some();
    if needs_entry && !agent_command_editable(base_id) {
        bail!("this agent's executable and environment cannot be changed");
    }
    if needs_entry {
        let command = command
            .or_else(|| default_def.commands.iter().find(|c| agl::shellenv::which(c).is_some()).cloned())
            .or_else(|| default_def.commands.first().cloned())
            .ok_or_else(|| anyhow!("{base_id} has no command"))?;
        let mut merged: std::collections::HashMap<String, String> =
            default_env.into_iter().collect();
        merged.extend(env);
        store_agent_entry(cfg, agl::config::CustomAgent {
            id: agent,
            name: Some(name),
            command,
            args: def.args,
            protocol: protocol_name(def.protocol).into(),
            env: merged,
            icon,
        });
    } else {
        cfg.custom_agents.retain(|entry| entry.id != agent);
    }
    Ok(())
}

fn store_agent_entry(cfg: &mut agl::config::Config, entry: agl::config::CustomAgent) {
    if let Some(existing) = cfg.custom_agents.iter_mut().find(|existing| existing.id == entry.id) {
        *existing = entry;
    } else {
        cfg.custom_agents.insert(0, entry);
    }
}

#[test]
fn a_copy_is_of_the_agent_noted_or_named() {
    let copies: HashMap<String, String> = [("agt_1".to_string(), "claude".to_string())].into();
    // Noted when it was saved.
    assert_eq!(base_among(&copies, "agt_1"), "claude");
    // Named so, as copies were before.
    assert_eq!(base_among(&copies, "codex-profile-3f2a"), "codex");
    // An agent of its own, added or built in.
    assert_eq!(base_among(&copies, "agt_2"), "agt_2");
    assert_eq!(base_among(&copies, "gemini"), "gemini");
}

#[test]
fn duplicate_agent_keeps_protocol_and_separates_config() {
    let mut cfg = agl::config::Config::default();
    let command = Some("/example/claude".to_string());
    update_agent_launch(
        &mut cfg, "claude".into(), None, "Claude Personal".into(), command.clone(),
        vec![("TEST_PROFILE".into(), "personal".into())],
    ).unwrap();
    update_agent_launch(
        &mut cfg, "claude-profile-test".into(), Some("claude"), "Claude Work".into(), command,
        vec![("TEST_PROFILE".into(), "work".into())],
    ).unwrap();

    let original = agl::agents::find_def(&cfg, "claude").unwrap();
    let copy = agl::agents::find_def(&cfg, "claude-profile-test").unwrap();
    assert_eq!(copy.commands, original.commands);
    assert!(copy.protocol == agl::agents::Protocol::Claude);
    assert_eq!(original.name, "Claude Personal");
    assert_eq!(copy.name, "Claude Work");
    assert_eq!(original.env, vec![("TEST_PROFILE".into(), "personal".into())]);
    assert_eq!(copy.env, vec![("TEST_PROFILE".into(), "work".into())]);
}

/// What the connection test asks for, and the answer it wants back.
const TEST_PROMPT: &str = "Connection test. Reply with exactly CODEANY_OK and nothing else. Do not use any tools.";
const TEST_ANSWER: &str = "CODEANY_OK";

/// Run one short turn with an agent on this machine, the way a thread
/// would (its executable and `extra_args` included), and time it. This
/// uses the agent's own account, so it may use a little of its quota.
pub fn test_agent(agent: String, extra_args: Vec<String>) -> impl Future<Output = Result<Duration>> + Send + 'static {
    spawn(async move {
        let started = Instant::now();
        let dir = std::env::temp_dir().join("codeany-agent-test");
        std::fs::create_dir_all(&dir)?;
        let local = backend(None);
        let ephemeral = matches!(
            agent_protocol(&agent),
            Some(agl::agents::Protocol::Claude | agl::agents::Protocol::Codex)
        );
        let meta = local
            .open_session(
                format!("codeany:test:{agent}:{}", uuid::Uuid::new_v4()),
                SessionOptions {
                    agent,
                    cwd: Some(dir),
                    model: None,
                    effort: None,
                    access: "read_only".into(),
                    resume: None,
                    extra_args,
                    ephemeral,
                },
            )
            .await?;
        let mut events = match local.subscribe(meta.id.clone()).await {
            Ok(events) => events,
            Err(err) => {
                local.close(meta.id);
                return Err(err);
            }
        };
        let turn = uuid::Uuid::new_v4().to_string();
        let sent = local.prompt(&meta.id, &turn, TEST_PROMPT.into(), "queue").await;
        let answer = match sent {
            Err(err) => Err(err),
            Ok(()) => tokio::time::timeout(Duration::from_secs(60), async {
                let mut text = String::new();
                while let Some(event) = events.next().await {
                    match event {
                        AgentEvent::TextDelta { text: delta, .. } => text.push_str(&delta),
                        AgentEvent::TurnEnded { outcome, error, .. } => {
                            return match outcome.as_str() {
                                "completed" => Ok(text),
                                _ => Err(anyhow!("{}", error.unwrap_or(outcome))),
                            };
                        }
                        AgentEvent::Error { message } => return Err(anyhow!("{message}")),
                        _ => {}
                    }
                }
                Err(anyhow!("the agent stopped before answering"))
            })
            .await
            .unwrap_or_else(|_| Err(anyhow!("no answer within 60 seconds"))),
        };
        local.close(meta.id.clone());
        let text = answer?;
        if !text.contains(TEST_ANSWER) {
            let shown: String = text.trim().chars().take(200).collect();
            bail!("unexpected answer: {shown}");
        }
        Ok(started.elapsed())
    })
}

/// Run one short connection test with `agent` on `machine` (`None` = this device).
pub fn test_agent_on(
    machine: Option<String>,
    agent: String,
    extra_args: Vec<String>,
) -> impl Future<Output = Result<Duration>> + Send + 'static {
    spawn(async move {
        let Some(machine) = machine else {
            return test_agent(agent, extra_args).await;
        };
        let reply = backend_for(Some(&machine), crate::sync::SERVICE)
            .call(
                "agents.test",
                json!({ "agent": agent, "extra_args": extra_args }),
            )
            .await?;
        let ms = reply["elapsed_ms"].as_u64().unwrap_or(0);
        Ok(Duration::from_millis(ms))
    })
}

/// Set the SDK identity and its private data home before dispatching any
/// command, including a re-exec as an agent or computer-use helper.
pub fn set_home() {
    let dir = crate::paths::agent_home();
    let exe = std::env::current_exe().expect("locate the CodeAny executable");
    agl::brand::set(agl::brand::Brand {
        cli_name: "codeany".into(),
        display_name: "CodeAny".into(),
        home: Some(dir),
        service_label: "ai.codeany.serve".into(),
        systemd_unit: "codeany.service".into(),
        releases: None,
        app_launcher: Some(exe.clone()),
        computer_helper: Some(exe),
        product: Some(agl::brand::Product {
            name: "CodeAny".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }),
        isolated_agents_default: true,
        ..agl::brand::Brand::default()
    }).expect("initialize CodeAny before using the agent SDK");
    // The SDK consults this variable before its brand. Never adopt an
    // unrelated daemon's home, or pass a CodeAny override to a user's own
    // CLI. CodeAny's helper processes initialize the same brand in main.
    // SAFETY: called once at process startup before creating any threads.
    unsafe { std::env::remove_var("AGL_HOME") };
    ensure_agent_runtime_env();
    crate::browser_bridge::register_agl_provider();
    crate::remote_workspace::register_agl_provider();
}

/// Default installation directories for CLIs whose installers may not be on a
/// headless service's PATH (Antigravity, Cursor), beyond what `agl::shellenv`
/// already checks.
fn extra_agent_bin_dirs(home: &std::path::Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(not(windows))]
    {
        for rel in [
            ".local/bin",
            ".antigravity/antigravity/bin",
            ".antigravity/bin",
            ".gemini/antigravity/bin",
            ".gemini/antigravity-cli/bin",
            ".cursor/bin",
        ] {
            dirs.push(home.join(rel));
        }
        dirs.push(PathBuf::from("/opt/antigravity/bin"));
        #[cfg(target_os = "macos")]
        {
            dirs.push(PathBuf::from("/Applications/Antigravity.app/Contents/Resources/app/bin"));
            dirs.push(home.join("Applications/Antigravity.app/Contents/Resources/app/bin"));
        }
    }
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()).map(PathBuf::from) {
            dirs.push(local.join("Antigravity").join("bin"));
            dirs.push(local.join("agy").join("bin"));
            dirs.push(local.join("Programs").join("Antigravity").join("bin"));
            dirs.push(local.join("Programs").join("cursor").join("resources").join("app").join("bin"));
            dirs.push(local.join("cursor-agent"));
        }
        if let Some(pf) = std::env::var_os("ProgramFiles").filter(|v| !v.is_empty()).map(PathBuf::from) {
            dirs.push(pf.join("Kiro-Cli"));
        }
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join("bin"));
        dirs.push(home.join(".kimi-code").join("bin"));
        dirs.push(home.join(".grok").join("bin"));
        dirs.push(home.join(".hermes").join("bin"));
        dirs.push(home.join(".antigravity").join("antigravity").join("bin"));
        dirs.push(home.join(".antigravity").join("bin"));
        dirs.push(home.join(".cursor").join("bin"));
    }
    dirs
}

/// Append `extra` directories to `existing` without duplicating entries or
/// changing existing precedence.
fn merge_path_entries(existing: Option<&std::ffi::OsStr>, extra: &[PathBuf]) -> Option<std::ffi::OsString> {
    let mut entries: Vec<PathBuf> = existing
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    let mut changed = false;
    for dir in extra {
        if !dir.as_os_str().is_empty() && !entries.contains(dir) {
            entries.push(dir.clone());
            changed = true;
        }
    }
    changed.then(|| std::env::join_paths(entries).ok()).flatten()
}

/// Ensure background services (such as Linux `systemd --user` units) have a
/// usable `SHELL` for `agl`'s login-shell probe and include Antigravity's
/// default installation directories on `PATH`.
/// Must be called once at process startup before spawning worker threads.
fn ensure_agent_runtime_env() {
    #[cfg(unix)]
    if std::env::var_os("SHELL").is_none_or(|s| s.is_empty()) {
        let detected = unix_login_shell().or_else(|| {
            ["/bin/bash", "/usr/bin/bash", "/bin/zsh", "/bin/sh"]
                .into_iter()
                .map(PathBuf::from)
                .find(|p| p.is_file())
        });
        if let Some(shell) = detected {
            // SAFETY: called once at process startup before creating any threads.
            unsafe { std::env::set_var("SHELL", shell) };
        }
    }
    let home = crate::paths::user_home();
    if !home.as_os_str().is_empty() {
        let extra = extra_agent_bin_dirs(&home);
        if let Some(merged) = merge_path_entries(std::env::var_os("PATH").as_deref(), &extra) {
            // SAFETY: called once at process startup before creating any threads.
            unsafe { std::env::set_var("PATH", merged) };
        }
    }
}

#[cfg(unix)]
fn unix_login_shell() -> Option<PathBuf> {
    use std::ffi::CStr;
    // SAFETY: called once at startup before any threads exist; `pw_shell` is a
    // valid NUL-terminated C string when `getpwuid` returns non-null.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_shell.is_null() {
            return None;
        }
        let s = CStr::from_ptr((*pw).pw_shell).to_str().ok()?.trim();
        let p = PathBuf::from(s);
        (!s.is_empty() && p.is_file()).then_some(p)
    }
}

/// Environment variables set on `codeany serve` so embedded local agents store
/// their conversations under `~/.codeany/agent/agents/<agent>` instead of
/// polluting the user's own agent apps (Codex / ChatGPT Desktop, Claude Code,
/// Antigravity, Kiro, Pi, OpenCode, OMP).
const ISOLATED_AGENT_ENV_KEYS: &[&str] = &[
    "CODEX_HOME",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "KIRO_HOME",
    "PI_CODING_AGENT_SESSION_DIR",
    "OPENCODE_DB",
];

struct OriginalAgentEnv {
    /// Original process-level values captured before isolation mutates `std::env`,
    /// used to restore a clean environment for user terminals (`pty_host`).
    process: Vec<(&'static str, Option<std::ffi::OsString>)>,
    codex_source: PathBuf,
    claude_source: PathBuf,
    kiro_source: PathBuf,
    codex_isolated: bool,
}

static ORIGINAL_AGENT_ENV: OnceLock<OriginalAgentEnv> = OnceLock::new();

/// The value of an isolated agent env var as the user's process originally had
/// it (before CodeAny redirected it to `~/.codeany/agent/agents/<agent>`).
pub fn original_agent_env(key: &str) -> Option<String> {
    if let Some(orig) = ORIGINAL_AGENT_ENV.get() {
        if let Some((_, val)) = orig.process.iter().find(|(k, _)| *k == key) {
            return val
                .as_ref()
                .map(|v| v.to_string_lossy().into_owned())
                .filter(|s| !s.trim().is_empty());
        }
    }
    std::env::var(key).ok().filter(|s| !s.trim().is_empty())
}

/// Resolve the user's real (non-isolated) agent config directories for linking
/// built-in skills so external TUI agents discover `~/.codeany/skills/codeany`.
pub fn user_skill_home_overrides() -> codeany_skills::AgentHomeOverrides {
    if let Some(orig) = ORIGINAL_AGENT_ENV.get() {
        return codeany_skills::AgentHomeOverrides {
            claude_dir: Some(orig.claude_source.clone()),
            codex_dir: Some(orig.codex_source.clone()),
            kiro_dir: Some(orig.kiro_source.clone()),
        };
    }
    codeany_skills::AgentHomeOverrides {
        claude_dir: original_agent_env("CLAUDE_CONFIG_DIR").map(PathBuf::from),
        codex_dir: original_agent_env("CODEX_HOME").map(PathBuf::from),
        kiro_dir: original_agent_env("KIRO_HOME").map(PathBuf::from),
    }
}

/// Restore user-facing agent environment variables on a child command (such as
/// an interactive shell in `pty_host`) so terminals opened through CodeAny keep
/// the user's own agent homes rather than CodeAny's isolated ones.
pub fn restore_agent_env(cmd: &mut std::process::Command) {
    let Some(orig) = ORIGINAL_AGENT_ENV.get() else { return };
    restore_agent_env_from(cmd, &orig.process);
}

/// Original process-level values of CodeAny-isolated agent env vars (or empty
/// if isolation has not run), for callers that construct custom environment
/// blocks directly (such as Windows ConPTY `CreateProcessW`).
pub fn restored_agent_env_pairs() -> Vec<(&'static str, Option<std::ffi::OsString>)> {
    ORIGINAL_AGENT_ENV
        .get()
        .map(|orig| orig.process.clone())
        .unwrap_or_default()
}

fn restore_agent_env_from(
    cmd: &mut std::process::Command,
    original: &[(&'static str, Option<std::ffi::OsString>)],
) {
    for (key, value) in original {
        match value {
            Some(v) => {
                cmd.env(key, v);
            }
            None => {
                cmd.env_remove(key);
            }
        }
    }
}

/// Top-level string setting of a `config.toml` (before the first `[table]`).
fn toml_top_level_string(config: &str, key: &str) -> Option<String> {
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            break;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        if k.trim() == key {
            let v = v.split('#').next().unwrap_or("").trim();
            return Some(v.trim_matches(|c| c == '"' || c == '\'').to_string());
        }
    }
    None
}

/// Whether Codex can safely run with an isolated `CODEX_HOME` without losing
/// its login. Codex hashes `CODEX_HOME` into its OS keychain key when using
/// keyring-only credentials; file-backed `auth.json` (the default) and API-key
/// auth share cleanly.
fn codex_can_isolate(source: &std::path::Path, has_api_key: bool) -> bool {
    if source.join("auth.json").is_file() || has_api_key {
        return true;
    }
    let config = std::fs::read_to_string(source.join("config.toml")).unwrap_or_default();
    let store = toml_top_level_string(&config, "cli_auth_credentials_store");
    !matches!(store.as_deref(), Some("keyring" | "auto"))
}

fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Generic directory sync for isolated agent homes: shares non-session config
/// and auth entries (symlinks on Unix, mtime-aware copies on Windows) while
/// leaving session/database/log entries isolated per CodeAny home.
fn sync_isolated_dir(
    source: &std::path::Path,
    target: &std::path::Path,
    is_session_entry: impl Fn(&str, bool) -> bool,
    is_refresh_entry: impl Fn(&str) -> bool,
) -> std::io::Result<()> {
    if same_path(source, target) {
        return Ok(());
    }
    let Ok(entries) = std::fs::read_dir(source) else {
        return Ok(());
    };
    std::fs::create_dir_all(target)?;
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else { continue };
        let src_path = entry.path();
        let Ok(meta) = std::fs::metadata(&src_path) else { continue };
        let is_dir = meta.is_dir();
        if is_session_entry(name, is_dir) {
            continue;
        }
        let dst_path = target.join(&name_os);
        #[cfg(unix)]
        {
            if std::fs::read_link(&dst_path).ok().as_deref() == Some(src_path.as_path()) {
                continue;
            }
            match std::fs::symlink_metadata(&dst_path) {
                Ok(dst_meta) => {
                    let broken_link = dst_meta.file_type().is_symlink() && !dst_path.exists();
                    let stale_file = !is_dir
                        && is_refresh_entry(name)
                        && !dst_meta.is_dir();
                    if broken_link || stale_file {
                        let _ = std::fs::remove_file(&dst_path);
                    } else {
                        continue;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => continue,
            }
            let _ = std::os::unix::fs::symlink(&src_path, &dst_path);
        }
        #[cfg(not(unix))]
        {
            if is_dir {
                continue;
            }
            let should_copy = match std::fs::metadata(&dst_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                Ok(dst_meta) if is_refresh_entry(name) => {
                    meta.modified().ok() > dst_meta.modified().ok()
                }
                _ => false,
            };
            if should_copy {
                let _ = std::fs::copy(&src_path, &dst_path);
            }
        }
    }
    Ok(())
}

fn has_runtime_file_suffix(lower: &str) -> bool {
    [".log", ".lock", ".sock", ".pid", ".tmp", "-wal", "-shm", "-journal", ".db", ".sqlite", ".sqlite3"]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

const CODEX_SESSION_DIRS: &[&str] = &[
    "sessions",
    "archived_sessions",
    "shell_snapshots",
    "log",
    "logs",
    "tmp",
    "temp",
    "caches",
    "sqlite",
    "db",
    "run",
    "locks",
    "lock",
    "conversations",
    "thread-writer-locks",
];

fn is_codex_session_entry(name: &str, is_dir: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    if is_dir {
        return CODEX_SESSION_DIRS.iter().any(|s| lower == *s);
    }
    matches!(
        lower.as_str(),
        // `config.toml` is synced as a rewritten copy in `sync_codex_config`
        // rather than a symlink (see below).
        "config.toml"
            | "history.jsonl"
            | "session_index.jsonl"
            | "version.json"
            | "internal_storage.json"
    ) || has_runtime_file_suffix(&lower)
}

fn is_codex_refresh_entry(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "auth.json" | "models_cache.json" | "installation_id"
    )
}

/// Rewrite bundled marketplace paths inside Codex's `config.toml` so they live
/// under the isolated `CODEX_HOME`. Codex refuses to load bundled plugins
/// (`browser`, `chrome`, `computer-use`, `unified-computer-use`, etc.) from a
/// `.tmp/bundled-marketplaces` path outside its active `CODEX_HOME`.
fn rewrite_codex_config(text: &str, source: &std::path::Path, target: &std::path::Path) -> String {
    let bundled = std::path::Path::new(".tmp").join("bundled-marketplaces");
    let to = target.join(&bundled).display().to_string();
    let mut from_candidates = vec![source.join(&bundled).display().to_string()];
    if let Ok(canon) = std::fs::canonicalize(source) {
        let canon_from = canon.join(&bundled).display().to_string();
        if !from_candidates.contains(&canon_from) {
            from_candidates.push(canon_from);
        }
    }
    let mut rewritten = text.to_string();
    for from in from_candidates {
        if from == to {
            continue;
        }
        rewritten = rewritten.replace(&from, &to);
        // On Windows, TOML basic strings escape backslashes (`\\`).
        if from.contains('\\') {
            let escaped_from = from.replace('\\', "\\\\");
            let escaped_to = to.replace('\\', "\\\\");
            rewritten = rewritten.replace(&escaped_from, &escaped_to);
        }
    }
    rewritten
}

static CODEX_CONFIG_SOURCES: Mutex<Option<HashMap<PathBuf, String>>> = Mutex::new(None);

fn write_private_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("config"),
        uuid::Uuid::new_v4().simple()
    ));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        use std::io::Write;
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        #[cfg(windows)]
        {
            let _ = std::fs::remove_file(path);
            if std::fs::rename(&tmp, path).is_ok() {
                return Ok(());
            }
        }
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Copy `source/config.toml` into `target/config.toml` with bundled marketplace
/// paths rewritten to `target`. Keeps Codex's own writes (e.g. `[projects]`
/// trust entries) out of the user's `config.toml` and avoids rewriting on every
/// periodic sync when the user's file has not changed.
fn sync_codex_config(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    let src = source.join("config.toml");
    let dst = target.join("config.toml");
    let text = match std::fs::read_to_string(&src) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(&dst).is_ok() {
                let _ = std::fs::remove_file(&dst);
            }
            if let Some(sources) = CODEX_CONFIG_SOURCES.lock().unwrap().as_mut() {
                sources.remove(&dst);
            }
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let dst_needs_replace = match std::fs::symlink_metadata(&dst) {
        Ok(m) => m.file_type().is_symlink() || !m.is_file(),
        Err(_) => true,
    };
    if !dst_needs_replace {
        let already_synced = CODEX_CONFIG_SOURCES
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|map| map.get(&dst))
            .is_some_and(|prev| *prev == text);
        if already_synced {
            return Ok(());
        }
    }
    let rewritten = rewrite_codex_config(&text, source, target);
    write_private_atomic(&dst, rewritten.as_bytes())?;
    CODEX_CONFIG_SOURCES
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(dst, text);
    Ok(())
}

/// Upgrade an existing isolated directory (created by an older CodeAny version
/// before it was shared) to a symlink pointing at `source/<name>`.
#[cfg(unix)]
fn upgrade_codex_shared_dir(source: &std::path::Path, target: &std::path::Path, name: &str) {
    let src = source.join(name);
    if !src.is_dir() {
        return;
    }
    let dst = target.join(name);
    if let Ok(meta) = std::fs::symlink_metadata(&dst) {
        if meta.file_type().is_symlink() {
            if std::fs::read_link(&dst).ok().as_deref() == Some(src.as_path()) {
                return;
            }
            let _ = std::fs::remove_file(&dst);
        } else if meta.is_dir() {
            if std::fs::remove_dir_all(&dst).is_err() {
                return;
            }
        } else {
            return;
        }
    }
    let _ = std::os::unix::fs::symlink(&src, &dst);
}

/// Link an auth lock file into the isolated Codex home so token refreshes share
/// the same lock as the user's home (even before `auth.lock` exists).
#[cfg(unix)]
fn link_codex_lock(source: &std::path::Path, target: &std::path::Path, name: &str, link_before_exists: bool) {
    let src = source.join(name);
    if !link_before_exists && !src.exists() {
        return;
    }
    let dst = target.join(name);
    if std::fs::read_link(&dst).ok().as_deref() == Some(src.as_path()) {
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(&dst) {
        if meta.is_dir() {
            return;
        }
        let _ = std::fs::remove_file(&dst);
    }
    let _ = std::os::unix::fs::symlink(&src, &dst);
}

fn sync_codex_dir(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    if same_path(source, target) {
        return Ok(());
    }
    std::fs::create_dir_all(target)?;
    #[cfg(unix)]
    {
        // `cache` holds Codex's remote plugin catalog and app tool caches;
        // sharing it avoids 25s+ cold-start timeouts when listing plugins.
        upgrade_codex_shared_dir(source, target, "cache");
    }
    sync_isolated_dir(source, target, is_codex_session_entry, is_codex_refresh_entry)?;
    #[cfg(unix)]
    {
        link_codex_lock(source, target, "auth.lock", true);
        link_codex_lock(source, target, "auth.json.lock", false);
    }
    sync_codex_config(source, target)?;
    Ok(())
}

const CLAUDE_SESSION_DIRS: &[&str] = &[
    "projects",
    "sessions",
    "session-env",
    "todos",
    "tasks",
    "debug",
    "file-history",
    "paste-cache",
    "shell-snapshots",
    "telemetry",
    "ide",
    "cache",
    "caches",
    "backups",
    "plans",
    "logs",
    "log",
    "tmp",
    "temp",
    "statsig",
    "downloads",
    "run",
    "locks",
    "lock",
];

fn is_claude_session_entry(name: &str, is_dir: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    if is_dir {
        return CLAUDE_SESSION_DIRS.iter().any(|s| lower == *s);
    }
    matches!(lower.as_str(), "history.jsonl" | "stats-cache.json")
        || has_runtime_file_suffix(&lower)
}

fn is_claude_refresh_entry(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".credentials.json" | "settings.json" | "settings.local.json"
    )
}

fn sync_claude_dir(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    sync_isolated_dir(source, target, is_claude_session_entry, is_claude_refresh_entry)
}

const KIRO_SESSION_DIRS: &[&str] = &[
    "sessions",
    "session-index",
    "session-leases",
    "session-relationships",
    "logs",
    "log",
    "tmp",
    "temp",
    "cache",
    "caches",
    "locks",
    "lock",
];

fn is_kiro_session_entry(name: &str, is_dir: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    if is_dir {
        return KIRO_SESSION_DIRS.iter().any(|s| lower == *s);
    }
    has_runtime_file_suffix(&lower)
}

fn is_kiro_refresh_entry(name: &str) -> bool {
    is_antigravity_auth_entry(name)
}

fn sync_kiro_dir(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    sync_isolated_dir(source, target, is_kiro_session_entry, is_kiro_refresh_entry)
}

/// Directories inside `~/.gemini/antigravity-cli` that hold per-session or
/// runtime state and must stay isolated per `--app-data-dir`.
const ANTIGRAVITY_SESSION_DIRS: &[&str] = &[
    "brain",
    "conversations",
    "sessions",
    "logs",
    "log",
    "tmp",
    "temp",
    "cache",
    "caches",
    "code_tracker",
    "implicit",
    "annotations",
    "browser_recordings",
    "daemon",
    "run",
    "locks",
    "lock",
    "scratch",
    "builtin",
];

fn is_antigravity_session_entry(name: &str, is_dir: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    if is_dir {
        return ANTIGRAVITY_SESSION_DIRS.iter().any(|s| lower == *s);
    }
    if matches!(lower.as_str(), "cli.log" | "acp.log" | "daemon.json" | "lock") {
        return true;
    }
    has_runtime_file_suffix(&lower)
}

fn is_antigravity_auth_entry(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["oauth", "auth", "cred", "token", "account", "login", "secret", "key"]
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Share non-session files (especially terminal OAuth/credential files on
/// headless Linux servers without a keyring) from `source` into an isolated
/// `--app-data-dir` `target`.
fn sync_antigravity_dir(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    sync_isolated_dir(source, target, is_antigravity_session_entry, is_antigravity_auth_entry)
}

/// Share the user's terminal `agy` login credentials and config into both of
/// CodeAny's isolated Antigravity data directories (`antigravity` for sessions
/// and `antigravity-probe` for model discovery).
pub(crate) fn sync_antigravity_auth() {
    let user_home = crate::paths::user_home();
    if user_home.as_os_str().is_empty() {
        return;
    }
    let gemini = user_home.join(".gemini");
    let primary = gemini.join("antigravity-cli");
    let fallback = gemini.join("antigravity");
    let source = if primary.is_dir() {
        primary
    } else if fallback.is_dir() {
        fallback
    } else {
        return;
    };
    let agents_root = agl::config::home().join("agents");
    for name in ["antigravity", "antigravity-probe"] {
        let _ = sync_antigravity_dir(&source, &agents_root.join(name));
    }
}

/// Initialize isolated data directories and process environment variables for
/// all local agents hosted by `codeany serve`.
/// Must be called once before creating worker threads (from `start_local`).
fn init_agent_isolation() {
    if ORIGINAL_AGENT_ENV.get().is_some() {
        sync_agent_homes();
        return;
    }
    let process: Vec<(&'static str, Option<std::ffi::OsString>)> = ISOLATED_AGENT_ENV_KEYS
        .iter()
        .map(|&k| (k, std::env::var_os(k)))
        .collect();
    // Warm up login-shell env while single-threaded so we learn any user-set
    // agent home paths (e.g. `CODEX_HOME`, `CLAUDE_CONFIG_DIR`) and API keys.
    agl::shellenv::warm_up();

    let user_home = crate::paths::user_home();
    let user_var = |key: &str| -> Option<String> {
        process
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.as_ref())
            .map(|v| v.to_string_lossy().into_owned())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| agl::shellenv::shell_var(key).filter(|s| !s.trim().is_empty()))
    };

    let codex_source = user_var("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".codex"));
    let claude_source = user_var("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".claude"));
    let claude_store = user_var("CLAUDE_SECURESTORAGE_CONFIG_DIR")
        .or_else(|| user_var("CLAUDE_CONFIG_DIR"))
        .unwrap_or_default();
    let kiro_source = user_var("KIRO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".kiro"));

    let has_codex_api_key = agl::shellenv::shell_var("OPENAI_API_KEY")
        .or_else(|| agl::shellenv::shell_var("CODEX_API_KEY"))
        .is_some_and(|v| !v.trim().is_empty());
    let codex_isolated = codex_can_isolate(&codex_source, has_codex_api_key);

    let agents_root = agl::config::home().join("agents");
    let codex_home = agents_root.join("codex");
    let claude_home = agents_root.join("claude");
    let kiro_home = agents_root.join("kiro");
    let pi_sessions = agents_root.join("pi").join("sessions");
    let omp_sessions = agents_root.join("omp").join("sessions");
    let opencode_dir = agents_root.join("opencode");
    let opencode_db = opencode_dir.join("opencode.db");

    for dir in [&codex_home, &claude_home, &kiro_home, &pi_sessions, &omp_sessions, &opencode_dir] {
        let _ = std::fs::create_dir_all(dir);
    }

    let need_shellenv_reload = ["CODEX_HOME", "KIRO_HOME"].iter().any(|&key| {
        let was_in_process = process.iter().any(|(k, v)| *k == key && v.is_some());
        !was_in_process && agl::shellenv::var(key).is_some()
    });

    // SAFETY: called once in `start_local()` before starting the tokio runtime
    // or spawning worker threads.
    unsafe {
        if codex_isolated {
            std::env::set_var("CODEX_HOME", &codex_home);
        } else {
            eprintln!(
                "codeany: keeping user's CODEX_HOME ({}) because Codex is configured for keyring-only credentials without auth.json",
                codex_source.display()
            );
        }
        std::env::set_var("CLAUDE_CONFIG_DIR", &claude_home);
        std::env::set_var("CLAUDE_SECURESTORAGE_CONFIG_DIR", &claude_store);
        std::env::set_var("KIRO_HOME", &kiro_home);
        std::env::set_var("PI_CODING_AGENT_SESSION_DIR", &pi_sessions);
        std::env::set_var("OPENCODE_DB", &opencode_db);
    }

    if need_shellenv_reload {
        // Re-resolve imported login-shell variables so `agl::shellenv::apply`
        // does not overwrite `CODEX_HOME` or `KIRO_HOME` with the login shell's.
        agl::shellenv::reload();
    }

    let _ = ORIGINAL_AGENT_ENV.set(OriginalAgentEnv {
        process,
        codex_source,
        claude_source,
        kiro_source,
        codex_isolated,
    });

    sync_agent_homes();
}

/// Sync user auth & config files into CodeAny's isolated agent homes so logins
/// refreshed outside CodeAny stay available without sharing session history.
pub(crate) fn sync_agent_homes() {
    crate::mcp_launch::sync_automation_mcp_configs();
    let agents_root = agl::config::home().join("agents");
    if let Some(orig) = ORIGINAL_AGENT_ENV.get() {
        if orig.codex_isolated {
            let _ = sync_codex_dir(&orig.codex_source, &agents_root.join("codex"));
        }
        let _ = sync_claude_dir(&orig.claude_source, &agents_root.join("claude"));
        let _ = sync_kiro_dir(&orig.kiro_source, &agents_root.join("kiro"));
    }
    sync_antigravity_auth();
}

/// Whether `agent` runs in a CodeAny-isolated data home on this machine.
pub(crate) fn is_agent_isolated(agent: &str) -> bool {
    let cfg = agl::config::Config::load().unwrap_or_default();
    // Respect copied/custom agents where the user explicitly set a custom data dir.
    if let Some(entry) = cfg.custom_agents.iter().find(|c| c.id == agent) {
        for key in ["CODEX_HOME", "CLAUDE_CONFIG_DIR", "KIRO_HOME", "PI_CODING_AGENT_SESSION_DIR", "OPENCODE_DB"] {
            if entry.env.get(key).is_some_and(|v| !v.trim().is_empty()) {
                return false;
            }
        }
    }
    let base = agent_base(agent);
    let protocol = agent_protocol(agent);
    if protocol == Some(agl::agents::Protocol::Codex) || base == "codex" {
        return ORIGINAL_AGENT_ENV.get().is_none_or(|o| o.codex_isolated);
    }
    if protocol == Some(agl::agents::Protocol::Claude) || base == "claude" {
        return true;
    }
    matches!(base.as_str(), "antigravity" | "kiro" | "pi" | "omp" | "opencode")
}

/// Extra CLI arguments that isolate agents whose session directory is set by
/// flags (`antigravity` via `--app-data-dir`, `omp` via `--session-dir`),
/// unless the caller already passed that flag explicitly.
fn isolation_extra_args(agent: &str, existing: &[String]) -> Vec<String> {
    let base = agent_base(agent);
    let has_flag = |flag: &str| {
        let prefix = format!("{flag}=");
        existing.iter().any(|arg| arg == flag || arg.starts_with(&prefix))
    };
    let agents_root = agl::config::home().join("agents");
    match base.as_str() {
        "antigravity" if !has_flag("--app-data-dir") && !has_flag("--app_data_dir") => {
            let Some(def) = builtin_agent("antigravity") else { return Vec::new() };
            agl::agents::isolation::args(&def, &agents_root.join("antigravity"))
        }
        "omp" if !has_flag("--session-dir") => {
            let Some(def) = builtin_agent("omp") else { return Vec::new() };
            let home = agents_root.join("omp");
            let _ = std::fs::create_dir_all(home.join("sessions"));
            agl::agents::isolation::args(&def, &home)
        }
        _ => Vec::new(),
    }
}

/// One-time migration when upgrading from unisolated local agent sessions:
/// removes pre-isolation `codeany:*` entries for isolated agents from agl's
/// `sessions.json` so agl does not attempt to resume native IDs stored in the
/// user's own agent home.
fn migrate_legacy_sessions_for_isolation(
    sessions_path: &std::path::Path,
    marker_path: &std::path::Path,
) -> Result<()> {
    if marker_path.is_file() {
        return Ok(());
    }
    if let Ok(bytes) = std::fs::read(sessions_path)
        && let Ok(mut sessions) = serde_json::from_slice::<Vec<Value>>(&bytes)
    {
        let before = sessions.len();
        sessions.retain(|session| {
            let is_codeany = session["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("codeany:"));
            if !is_codeany {
                return true;
            }
            let Some(agent) = session["agent"].as_str() else {
                return true;
            };
            if !is_agent_isolated(agent) {
                return true;
            }
            // Keep sessions that already recorded an isolated agent_home or flag.
            if session["agent_home"].as_str().is_some_and(|s| !s.is_empty()) {
                return true;
            }
            let base = agent_base(agent);
            if matches!(base.as_str(), "antigravity" | "omp") {
                let has_iso_flag = session["extra_args"]
                    .as_array()
                    .is_some_and(|args| {
                        args.iter().filter_map(Value::as_str).any(|a| {
                            a == "--app-data-dir"
                                || a.starts_with("--app-data-dir=")
                                || a == "--session-dir"
                                || a.starts_with("--session-dir=")
                        })
                    });
                if has_iso_flag {
                    return true;
                }
            }
            false
        });
        if sessions.len() != before {
            agl::config::write_private(sessions_path, &serde_json::to_vec_pretty(&sessions)?)?;
        }
    }
    if let Some(parent) = marker_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(marker_path, b"1\n");
    Ok(())
}

/// The SDK's private helper modes execute with this product's own macOS
/// privacy grants. All three launches (including the re-exec) have the
/// same CodeAny executable as parent. A configurable data directory is
/// useful for isolation, but cannot establish the caller's code identity.
pub fn helper_from_args() -> Option<i32> {
    #[cfg(target_os = "macos")]
    if std::env::args_os().nth(1).is_some_and(|arg| {
        arg == agl::app::HOLD_ARG || arg == "__held" || arg == agl::computer::HELPER_ARG
    }) && !codeany_parent() {
        eprintln!("codeany: only the CodeAny service can start this helper");
        return Some(126);
    }
    agl::app::hold_from_args()
}

#[cfg(target_os = "macos")]
fn codeany_parent() -> bool {
    use std::os::unix::ffi::OsStringExt;
    let mut path = vec![0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: proc_pidpath receives a writable buffer of the indicated length.
    let size = unsafe { libc::proc_pidpath(libc::getppid(), path.as_mut_ptr().cast(), path.len() as u32) };
    if size <= 0 {
        return false;
    }
    path.truncate(size as usize);
    let parent = PathBuf::from(std::ffi::OsString::from_vec(path)).canonicalize();
    let this = std::env::current_exe().and_then(|path| path.canonicalize());
    matches!((parent, this), (Ok(parent), Ok(this)) if parent == this)
}

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("codeany-agents")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

/// Run `fut` on the tokio runtime; await the result from any executor.
pub fn spawn<T: Send + 'static>(
    fut: impl Future<Output = Result<T>> + Send + 'static,
) -> impl Future<Output = Result<T>> + Send + 'static {
    let (tx, rx) = oneshot::channel();
    runtime().spawn(async move {
        let _ = tx.send(fut.await);
    });
    async move { rx.await.map_err(|_| anyhow!("the agent runtime stopped"))? }
}

// ---------------------------------------------------------------------------
// This machine's daemon
// ---------------------------------------------------------------------------

/// Where this machine's agl daemon listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
}

impl Endpoint {
    pub fn url(&self) -> String {
        format!("ws://127.0.0.1:{}/ws?token={}", self.port, self.token)
    }
}

/// The daemon this process runs, once started.
struct AgentHost {
    daemon: agl::daemon::EmbeddedDaemon,
    endpoint: Endpoint,
    auth_sync: tokio::task::JoinHandle<()>,
    #[cfg(target_os = "macos")]
    listener: tokio::task::JoinHandle<()>,
}

impl AgentHost {
    async fn shutdown(self) {
        self.auth_sync.abort();
        #[cfg(target_os = "macos")]
        self.listener.abort();
        self.daemon.shutdown().await;
    }
}

static OWN: tokio::sync::Mutex<Option<AgentHost>> = tokio::sync::Mutex::const_new(None);
static HOST: AtomicBool = AtomicBool::new(false);

/// Migrate sessions created before CodeAny supplied its own launcher.
/// The SDK reuses the saved app_name when reopening a session by name.
#[cfg(target_os = "macos")]
fn brand_saved_sessions(path: &std::path::Path) -> Result<()> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let mut sessions: Vec<Value> = serde_json::from_slice(&bytes)?;
    let mut changed = false;
    for session in &mut sessions {
        if session["name"].as_str().is_some_and(|name| name.starts_with("codeany:"))
            && session["app_name"].is_null()
        {
            session["app_name"] = json!("CodeAny");
            changed = true;
        }
    }
    if changed {
        agl::config::write_private(path, &serde_json::to_vec_pretty(&sessions)?)?;
    }
    Ok(())
}

fn is_agl_daemon_cmdline(cmdline: &str) -> bool {
    let lower = cmdline.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    tokens.windows(2).any(|pair| {
        let exe = pair[0].trim_matches(|c| c == '"' || c == '\'');
        let is_agl_bin = exe == "agl"
            || exe.ends_with("/agl")
            || exe.ends_with("\\agl")
            || exe == "agl.exe"
            || exe.ends_with("/agl.exe")
            || exe.ends_with("\\agl.exe");
        is_agl_bin && pair[1] == "daemon"
    })
}

#[cfg(unix)]
fn reclaim_stray_agl_daemon() -> bool {
    let file = agl::config::daemon_file();
    let Ok(bytes) = std::fs::read(&file) else { return false };
    let Ok(info) = serde_json::from_slice::<Value>(&bytes) else { return false };
    let Some(pid) = info["pid"].as_u64().and_then(|p| u32::try_from(p).ok()) else { return false };
    if pid <= 1 || pid == std::process::id() || !crate::device_cli::pid_alive(pid) {
        return false;
    }
    let Ok(output) = crate::command("ps")
        .args(["-p", &pid.to_string(), "-o", "args="])
        .output()
    else {
        return false;
    };
    if !output.status.success() || !is_agl_daemon_cmdline(&String::from_utf8_lossy(&output.stdout)) {
        return false;
    }
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else { return false };
    eprintln!(
        "codeany: stopping standalone agl daemon pid {pid} holding {}",
        agl::config::home().display()
    );
    // SAFETY: `pid` was verified to be a standalone `agl daemon` owning our agent directory.
    unsafe {
        let _ = libc::kill(raw_pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while crate::device_cli::pid_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if crate::device_cli::pid_alive(pid) {
        // SAFETY: escalating to SIGKILL on the verified standalone `agl daemon`.
        unsafe {
            let _ = libc::kill(raw_pid, libc::SIGKILL);
        }
        let kill_deadline = Instant::now() + Duration::from_secs(3);
        while crate::device_cli::pid_alive(pid) && Instant::now() < kill_deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    if !crate::device_cli::pid_alive(pid) {
        let _ = std::fs::remove_file(&file);
        return true;
    }
    false
}

#[cfg(not(unix))]
fn reclaim_stray_agl_daemon() -> bool {
    false
}

/// Only the process holding CodeAny's engine lock embeds the SDK. A
/// desktop connects through its core, even if another agent daemon happens
/// to be running under the same login.
pub async fn local_endpoint() -> Result<Endpoint> {
    anyhow::ensure!(HOST.load(Ordering::Acquire), "only the CodeAny service hosts agents");
    let mut own = OWN.lock().await;
    if let Some(d) = own.as_ref().filter(|d| d.daemon.is_running()) {
        return Ok(d.endpoint.clone());
    }
    if let Some(stopped) = own.take() {
        stopped.shutdown().await;
    }
    {
        let home = agl::config::home();
        let sdk_lock = match agl::daemon::HomeLock::acquire(&home, agl::daemon::HOME_LOCK_WAIT).await? {
            Some(lock) => Some(lock),
            None => {
                // `codeany serve` already owns `engine.lock`, so if `daemon.lock`
                // is held it is usually a standalone `agl daemon` launched against
                // `~/.codeany/agent` while CodeAny was down. Reclaim it and retry.
                let reclaimed = tokio::task::spawn_blocking(reclaim_stray_agl_daemon)
                    .await
                    .unwrap_or(false);
                if reclaimed {
                    agl::daemon::HomeLock::acquire(&home, agl::daemon::HOME_LOCK_WAIT).await?
                } else {
                    None
                }
            }
        };
        let _sdk_lock = sdk_lock.context("the CodeAny agent directory is busy")?;
        // A crash can leave a daemon.json whose PID is eventually reused.
        // With the SDK lock available and its recorded port refusing TCP,
        // the process described there cannot still be serving this home.
        let file = agl::config::daemon_file();
        if let Ok(bytes) = std::fs::read(&file)
            && let Ok(info) = serde_json::from_slice::<Value>(&bytes)
            && let Some(port) = info["port"].as_u64().and_then(|p| u16::try_from(p).ok())
            && tokio::time::timeout(
                Duration::from_secs(1),
                tokio::net::TcpStream::connect(("127.0.0.1", port)),
            )
            .await
            .is_ok_and(|res| res.is_err_and(|err| err.kind() == std::io::ErrorKind::ConnectionRefused))
        {
            std::fs::remove_file(file)?;
        }
        #[cfg(target_os = "macos")]
        brand_saved_sessions(&agl::config::sessions_path()).context("read CodeAny's saved agent sessions")?;
        migrate_legacy_sessions_for_isolation(
            &agl::config::sessions_path(),
            &agl::config::home().join("agents").join(".isolated-v1"),
        )
        .context("migrate saved agent sessions for isolation")?;
    }
    let port = std::env::var("CODEANY_AGL_PORT").ok().and_then(|p| p.parse::<u16>().ok());
    #[cfg(target_os = "macos")]
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port.unwrap_or(0))).await?;
    sync_agent_homes();
    let cfg = agl::config::Config::load()?;
    let opts = agl::daemon::DaemonOptions {
        port: Some(if cfg!(target_os = "macos") { 0 } else { port.unwrap_or(0) }),
        parent_pid: None,
        token: Some(uuid::Uuid::new_v4().simple().to_string()),
    };
    let d = agl::daemon::spawn_embedded(cfg, opts)
        .await
        .context("the agent service failed to start")?;
    let endpoint = Endpoint { port: d.port, token: d.token.clone() };
    #[cfg(target_os = "macos")]
    let (endpoint, listener) = {
        // Older clients (including phones) call the SDK directly without an
        // app_name. Supply the same launcher at this machine's boundary.
        let published = Endpoint { port: listener.local_addr()?.port(), token: uuid::Uuid::new_v4().simple().to_string() };
        let path = format!("/ws?token={}", published.token);
        let upstream = endpoint.url();
        let listener = tokio::spawn(async move {
            loop {
                let (socket, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(err) => {
                        eprintln!("codeany: agent proxy listener accept error: {err}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let path = path.clone();
                let upstream = upstream.clone();
                tokio::spawn(async move {
                    let Ok(incoming) = accept_socket(socket, &path).await else { return };
                    let Ok((sdk, _)) = tokio_tungstenite::connect_async(upstream).await else { return };
                    relay(incoming, Box::new(sdk), branded_frame).await;
                });
            }
        });
        (published, listener)
    };
    let auth_sync = tokio::spawn(async {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        interval.tick().await;
        loop {
            interval.tick().await;
            sync_agent_homes();
        }
    });
    *own = Some(AgentHost {
        daemon: d,
        endpoint: endpoint.clone(),
        auth_sync,
        #[cfg(target_os = "macos")]
        listener,
    });
    Ok(endpoint)
}

/// Older protocol clients use the SDK without a product name. Keep
/// requests, their IDs and all unknown protocol fields intact.
#[cfg(target_os = "macos")]
fn branded_frame(frame: Message) -> Message {
    let Message::Text(ref text) = frame else { return frame };
    let Ok(mut value) = serde_json::from_str::<Value>(text) else { return frame };
    match value["method"].as_str() {
        Some("session.create") if value["params"].is_object() => {
            value["params"]["app_name"] = json!("CodeAny");
            if let Some(agent) = value["params"]["agent"].as_str().map(str::to_string) {
                let existing: Vec<String> = value["params"]["extra_args"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect();
                let iso_args = isolation_extra_args(&agent, &existing);
                if !iso_args.is_empty() {
                    let mut merged = existing;
                    merged.extend(iso_args);
                    value["params"]["extra_args"] = json!(merged);
                }
            }
        }
        Some("exec" | "exec.start") if value["params"].is_object() => {
            value["params"]["app_name"] = json!("CodeAny");
        }
        Some("tools.call") if value["params"]["name"] == "exec" && value["params"]["arguments"].is_object() => {
            value["params"]["arguments"]["app_name"] = json!("CodeAny");
        }
        _ => return frame,
    }
    Message::Text(value.to_string().into())
}

type LocalSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

async fn accept_socket(socket: tokio::net::TcpStream, expected_path: &str) -> Result<LocalSocket> {
    let check = |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
        if req.uri().path_and_query().is_some_and(|p| p.as_str() == expected_path) {
            Ok(resp)
        } else {
            let mut denied = tokio_tungstenite::tungstenite::handshake::server::ErrorResponse::new(None);
            *denied.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
            Err(denied)
        }
    };
    Ok(tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::accept_hdr_async(socket, check)).await??)
}

async fn relay(incoming: LocalSocket, upstream: crate::remote::Ws, transform: fn(Message) -> Message) {
    let (mut to_upstream, from_upstream) = upstream.split();
    let (mut to_client, from_client) = incoming.split();
    tokio::select! {
        _ = from_upstream.forward(&mut to_client) => {}
        _ = from_client.map(|r| r.map(transform)).forward(&mut to_upstream) => {}
    }
}

/// Initialize the SDK before publishing any of the core's endpoints.
pub fn start_local() -> Result<()> {
    init_agent_isolation();
    HOST.store(true, Ordering::Release);
    if let Err(err) = runtime().block_on(local_endpoint()) {
        HOST.store(false, Ordering::Release);
        return Err(err.context("start CodeAny's agent service"));
    }
    Ok(())
}

/// Stop the daemon this process runs, and every agent process it owns.
/// Leaves a daemon another CodeAny runs alone. Blocks for up to 5 seconds.
pub fn shutdown() {
    HOST.store(false, Ordering::Release);
    runtime().block_on(async {
        crate::remote_workspace::shutdown_jobs().await;
        let Some(d) = OWN.lock().await.take() else { return };
        let _ = tokio::time::timeout(Duration::from_secs(5), d.shutdown()).await;
    });
}

// ---------------------------------------------------------------------------
// Connections
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ConnState {
    Connecting,
    Connected,
    /// The last attempt failed; retrying.
    Failed(String),
}

struct Sub {
    senders: Vec<mpsc::UnboundedSender<AgentEvent>>,
    /// All listeners wait for the first wire subscription before submitting a prompt.
    ready: Arc<tokio::sync::OnceCell<()>>,
    last_seq: u64,
    /// Live events may arrive before history while a dropped connection catches up.
    replay: Option<Vec<EventEnvelope>>,
}

impl Sub {
    fn deliver(&mut self, envelope: &EventEnvelope) {
        if envelope.seq > self.last_seq {
            self.last_seq = envelope.seq;
            self.senders.retain(|tx| tx.unbounded_send(envelope.event.clone()).is_ok());
        }
    }

    fn caught_up(&mut self, mut history: Vec<EventEnvelope>) {
        history.extend(self.replay.take().unwrap_or_default());
        history.sort_by_key(|envelope| envelope.seq);
        for envelope in history {
            self.deliver(&envelope);
        }
    }
}

type Pending = HashMap<String, tokio::sync::oneshot::Sender<Result<Value>>>;

struct Shared {
    machine: Option<String>,
    /// The nex service on `machine`: `agl`, or CodeAny's own `codeany`.
    service: &'static str,
    out: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
    pending: Mutex<Pending>,
    subs: Mutex<HashMap<String, Sub>>,
    next: AtomicU64,
    state: watch::Sender<ConnState>,
    /// Ends the connection for good (see [`forget`]).
    stop: tokio_util::sync::CancellationToken,
}

/// One agl daemon, local or on another machine, over one WebSocket that is
/// reopened whenever it drops.
pub struct Backend {
    shared: Arc<Shared>,
}

type BackendKey = (Option<String>, &'static str);
static BACKENDS: Mutex<Option<HashMap<BackendKey, Arc<Backend>>>> = Mutex::new(None);

/// The backend for `machine` (a nex device id, or a paired device's
/// `peer:` id), `None` for this machine.
pub fn backend(machine: Option<&str>) -> Arc<Backend> {
    backend_for(machine, "agl")
}

/// Whether this window talks to `machine`'s agents right now. Only looks:
/// it never opens a connection.
pub fn is_connected(machine: &str) -> bool {
    BACKENDS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|all| all.get(&(Some(machine.to_string()), "agl")))
        .is_some_and(|b| b.state() == ConnState::Connected)
}

/// How the connection to `machine`'s agents is, if one was ever asked for.
/// Only looks, like [`is_connected`].
pub fn state_of(machine: &str) -> Option<ConnState> {
    state_of_service(machine, "agl")
}

/// How the connection to a named service (`agl` or `codeany`) on `machine` is,
/// if one was ever asked for. Only looks, never opens a connection.
pub fn state_of_service(machine: &str, service: &'static str) -> Option<ConnState> {
    BACKENDS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|all| all.get(&(Some(machine.to_string()), service)))
        .map(|b| b.state())
}

/// Drop every connection to `machine` and stop reconnecting: it was removed.
pub fn forget(machine: &str) {
    let Some(all) = &mut *BACKENDS.lock().unwrap() else { return };
    all.retain(|(m, _), backend| {
        let gone = m.as_deref() == Some(machine);
        if gone {
            backend.shared.stop.cancel();
        }
        !gone
    });
}

/// A connection to `service` on `machine`, kept up like [`backend`]'s.
pub fn backend_for(machine: Option<&str>, service: &'static str) -> Arc<Backend> {
    let key = (machine.map(str::to_string), service);
    let mut all = BACKENDS.lock().unwrap();
    all.get_or_insert_with(HashMap::new)
        .entry(key.clone())
        .or_insert_with(|| Arc::new(Backend::start(key.0, service)))
        .clone()
}

/// Open a service from the engine or its desktop client. The engine owns
/// the remote credentials, account connection, pairing and SSH tunnels.
pub async fn open(machine: Option<&str>, service: &str) -> Result<crate::remote::Ws> {
    // Local persistent terminals connect directly to the standalone `pty-daemon`
    // so desktop restarts and `codeany serve` upgrades never drop live shells.
    if machine.is_none() && service == crate::pty_host::SERVICE && cfg!(unix) {
        let (ws, _) = tokio_tungstenite::connect_async(crate::pty_host::server_url().await?)
            .await
            .context("connect to the CodeAny terminal daemon")?;
        return Ok(Box::new(ws));
    }
    if crate::desktop_core::is_client() {
        let params = json!({ "machine": machine, "service": service });
        let reply = tokio::task::spawn_blocking(move || crate::device_cli::desktop_call("backend.open", params)).await??;
        let url = reply.as_str().context("CodeAny did not provide a service address")?;
        let (ws, _) = tokio_tungstenite::connect_async(url).await.context("connect to the CodeAny service")?;
        return Ok(Box::new(ws));
    }
    match machine {
        None => {
            let (ws, _) = tokio_tungstenite::connect_async(local_service_url(service).await?).await?;
            Ok(Box::new(ws))
        }
        Some(device) => crate::remote::connect(device, service).await,
    }
}

async fn local_service_url(service: &str) -> Result<String> {
    match service {
        crate::remote::SERVICE => Ok(local_endpoint().await?.url()),
        crate::sync::SERVICE => crate::sync::server_url().await,
        crate::pty_host::SERVICE => crate::pty_host::server_url().await,
        crate::browser_host::SERVICE => crate::browser_host::server_url().await,
        _ => bail!("unknown CodeAny service"),
    }
}

/// Only the authenticated local desktop API can open these connections.
/// A one-use loopback WebSocket preserves binary terminal frames, live
/// agent events and request multiplexing on the remote service.
pub async fn desktop_request(method: &str, params: Value) -> Result<Value> {
    anyhow::ensure!(method == "backend.open", "unknown desktop backend request");
    let service = params["service"].as_str().context("a service is required")?;
    anyhow::ensure!(
        matches!(
            service,
            crate::remote::SERVICE
                | crate::sync::SERVICE
                | crate::pty_host::SERVICE
                | crate::browser_host::SERVICE
        ),
        "unknown CodeAny service"
    );
    let Some(machine) = params["machine"].as_str() else {
        return Ok(json!(local_service_url(service).await?));
    };
    let remote = crate::remote::connect(machine, service).await?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let route = format!("/{}", uuid::Uuid::new_v4().simple());
    let url = format!("ws://127.0.0.1:{port}{route}");
    tokio::spawn(async move {
        let accept = async {
            loop {
                let (socket, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                if let Ok(ws) = accept_socket(socket, &route).await {
                    return std::io::Result::Ok(ws);
                }
            }
        };
        let Ok(Ok(desktop)) = tokio::time::timeout(Duration::from_secs(10), accept).await else { return };
        drop(listener);
        relay(desktop, remote, std::convert::identity).await;
    });
    Ok(json!(url))
}

impl Backend {
    fn start(machine: Option<String>, service: &'static str) -> Backend {
        let shared = Arc::new(Shared {
            machine,
            service,
            out: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            subs: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            state: watch::Sender::new(ConnState::Connecting),
            stop: tokio_util::sync::CancellationToken::new(),
        });
        let running = shared.clone();
        runtime().spawn(async move {
            // Dropping the run closes its connection.
            tokio::select! {
                _ = running.stop.cancelled() => {}
                _ = running.clone().run() => {}
            }
            // Whoever still waits on it learns at once.
            *running.out.lock().unwrap() = None;
            for (_, tx) in running.pending.lock().unwrap().drain() {
                let _ = tx.send(Err(anyhow!("{} was removed", running.label())));
            }
            if running.stop.is_cancelled() {
                running.state.send_replace(ConnState::Failed("removed".into()));
            }
        });
        Backend { shared }
    }

    pub fn state(&self) -> ConnState {
        self.shared.state.borrow().clone()
    }

    /// One request; the reply's `result`.
    pub fn call(&self, method: &str, params: Value) -> impl Future<Output = Result<Value>> + Send + 'static {
        let shared = self.shared.clone();
        let method = method.to_string();
        spawn(async move { shared.call(&method, params).await })
    }

    /// Installed agents and what agl can do with each.
    pub fn detect(&self) -> impl Future<Output = Result<Vec<AgentInfo>>> + Send + 'static {
        let is_local = self.shared.machine.is_none();
        if is_local {
            sync_agent_homes();
        }
        let call = self.call("agents.list", json!({}));
        async move {
            let mut agents: Vec<AgentInfo> = serde_json::from_value(call.await?)?;
            enrich_agent_install_commands(&mut agents, is_local);
            agents.sort_by_key(|agent| builtin_agent_ids().contains(&agent.id));
            Ok(agents)
        }
    }

    /// Each agent's newest published version and whether the installed one
    /// is behind it, by agent. Asks the network: on demand only.
    pub fn check_updates(&self) -> impl Future<Output = Result<HashMap<String, AgentUpdate>>> + Send + 'static {
        let call = self.call("agents.list", json!({ "check_updates": true }));
        async move {
            let agents: Vec<AgentInfo> = serde_json::from_value(call.await?)?;
            Ok(agents
                .into_iter()
                .map(|agent| (agent.id, AgentUpdate { latest: agent.latest_version, available: agent.update.as_deref() == Some("available") }))
                .collect())
        }
    }

    /// Models an agent offers, without starting a conversation. Optionally
    /// takes the detected executable path on the target machine for fallback
    /// CLI probing (e.g. Cursor CLI).
    pub fn list_models(
        &self,
        agent: &str,
        bin_path: Option<String>,
    ) -> impl Future<Output = Result<Vec<ModelInfo>>> + Send + 'static {
        if self.shared.machine.is_none() {
            sync_agent_homes();
        }
        let shared = self.shared.clone();
        let agent = agent.to_string();
        let is_cursor = is_cursor_agent(&agent, bin_path.as_deref());
        spawn(async move {
            let value = shared.call("agents.models", json!({ "agent": agent })).await?;
            let mut models: Vec<ModelInfo> = value["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| serde_json::from_value::<ModelInfo>(m.clone()).ok())
                .filter_map(sanitize_model_info)
                .collect();
            if models.is_empty() && is_cursor {
                models = probe_cursor_models(&shared, bin_path.as_deref()).await;
            }
            Ok(models)
        })
    }

    /// The machine's home directory, where a remote folder picker starts.
    pub fn home(&self) -> impl Future<Output = Result<PathBuf>> + Send + 'static {
        let call = self.call("machine.info", json!({}));
        async move {
            let info = call.await?;
            info["home"]
                .as_str()
                .filter(|h| !h.is_empty())
                .map(PathBuf::from)
                .ok_or_else(|| anyhow!("CodeAny there is too old to report its home folder"))
        }
    }

    /// A bot's default workspace folder on the backend's machine
    /// (`${CODEANY_HOME:-$HOME/.codeany}/bots/<bot>/workspace`), created if absent.
    pub fn bot_workspace(&self, bot_id: &str) -> impl Future<Output = Result<PathBuf>> + Send + 'static {
        let shared = self.shared.clone();
        let bot = bot_id.to_string();
        spawn(async move {
            crate::desktop_core::check_profile_id(&bot)?;
            let cmd = format!(
                "dir=\"${{CODEANY_HOME:-$HOME/.codeany}}/bots/{bot}/workspace\"; mkdir -p \"$dir\" && printf '%s' \"$dir\""
            );
            if let Ok(out) = shared
                .call("exec", json!({ "command": cmd, "timeout_ms": 10_000 }))
                .await
                && out["exit_code"].as_i64() == Some(0)
            {
                let path = out["stdout"].as_str().unwrap_or_default().trim();
                if !path.is_empty() {
                    return Ok(PathBuf::from(path));
                }
            }
            // Fallback for remote devices without `/bin/sh` (e.g. Windows).
            let info = shared.call("machine.info", json!({})).await?;
            let home = info["home"]
                .as_str()
                .filter(|h| !h.is_empty())
                .map(PathBuf::from)
                .ok_or_else(|| anyhow!("CodeAny there is too old to report its home folder"))?;
            let workspace = crate::paths::remote_join(
                &crate::paths::remote_join(
                    &crate::paths::remote_join(&home, ".codeany"),
                    "bots",
                ),
                &bot,
            );
            let workspace = crate::paths::remote_join(&workspace, "workspace");
            let sync = backend_for(shared.machine.as_deref(), crate::sync::SERVICE);
            let _ = sync.call("fs.mkdir", json!({ "path": &workspace })).await;
            Ok(workspace)
        })
    }

    /// The folders in `dir`, by name, on the backend's machine.
    pub fn list_dirs(&self, dir: PathBuf) -> impl Future<Output = Result<Vec<String>>> + Send + 'static {
        let shared = self.shared.clone();
        spawn(async move {
            let sync = backend_for(shared.machine.as_deref(), crate::sync::SERVICE);
            match sync.call("fs.ls", json!({ "path": &dir, "all": true })).await {
                Ok(reply) => {
                    let mut dirs: Vec<String> = reply["entries"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|e| matches!(e["kind"].as_str(), Some("dir" | "symlink_dir")))
                        .filter_map(|e| e["name"].as_str().map(str::to_string))
                        .collect();
                    dirs.sort_by_key(|d| (d.starts_with('.'), d.to_lowercase()));
                    return Ok(dirs);
                }
                Err(fs_err) => {
                    // Real filesystem errors from `fs.ls` (missing path, permission denied)
                    // should be surfaced directly rather than masked by a POSIX `ls` fallback.
                    let msg = format!("{fs_err:#}");
                    if msg.contains("read directory ") {
                        return Err(fs_err);
                    }
                    // Fallback to POSIX `ls` for older remotes that do not expose `fs.ls`.
                    match shared
                        .call("exec", json!({ "argv": ["ls", "-1Ap", &dir], "timeout_ms": 10_000 }))
                        .await
                    {
                        Ok(out) if out["exit_code"].as_i64() == Some(0) => {
                            let mut dirs: Vec<String> = out["stdout"]
                                .as_str()
                                .unwrap_or_default()
                                .lines()
                                .filter_map(|l| l.strip_suffix('/'))
                                .map(str::to_string)
                                .collect();
                            dirs.sort_by_key(|d| (d.starts_with('.'), d.to_lowercase()));
                            Ok(dirs)
                        }
                        _ => Err(fs_err),
                    }
                }
            }
        })
    }

    /// Finish closing the predecessor of a fresh session. Repeating a close
    /// whose reply was lost succeeds when the session is already gone.
    pub async fn close_for_reset(&self, id: &str) -> Result<()> {
        let sessions: Vec<SessionMeta> = serde_json::from_value(self.call("session.list", json!({})).await?)?;
        if let Some(session) = sessions.iter().find(|s| s.id == id) {
            if session.tasks.iter().any(|task| task.running()) || matches!(session.status.as_str(), "starting" | "running" | "waiting") {
                bail!("the previous session still has work running");
            }
            self.call("session.close", json!({ "session_id": id })).await?;
        }
        self.shared.subs.lock().unwrap().remove(id);
        Ok(())
    }

    /// Open the session called `name`, creating it on first use. `resume`
    /// attaches a new session to an existing native conversation.
    pub fn open_session(
        &self,
        name: String,
        opts: SessionOptions,
    ) -> impl Future<Output = Result<SessionMeta>> + Send + 'static {
        let shared = self.shared.clone();
        spawn(async move {
            let mut extra_args = opts.extra_args;
            if shared.machine.is_none() {
                sync_agent_homes();
                extra_args.extend(isolation_extra_args(&opts.agent, &extra_args));
            }
            let mut params = json!({
                "agent": opts.agent,
                "cwd": opts.cwd,
                "model": opts.model,
                "effort": opts.effort,
                "access": opts.access,
                "name": name,
                "resume": opts.resume,
                "extra_args": extra_args,
            });
            if opts.ephemeral {
                params["ephemeral"] = json!(true);
            }
            let meta: SessionMeta = serde_json::from_value(
                shared
                    .call("session.create", params)
                    .await?,
            )?;
            // A reused session keeps its old settings; bring them up to date.
            if meta.access != opts.access || meta.model != opts.model || meta.effort != opts.effort {
                let value = shared
                    .call(
                        "session.configure",
                        json!({
                            "session_id": meta.id,
                            "access": opts.access,
                            // In session.configure, null keeps the current option
                            // and an empty string restores the agent's default.
                            "model": opts.model.unwrap_or_default(),
                            "effort": opts.effort.unwrap_or_default(),
                        }),
                    )
                    .await?;
                return Ok(serde_json::from_value(value)?);
            }
            Ok(meta)
        })
    }

    /// Every event of one session, from now on, across reconnects.
    pub fn subscribe(&self, session_id: String) -> impl Future<Output = Result<mpsc::UnboundedReceiver<AgentEvent>>> + Send + 'static {
        let shared = self.shared.clone();
        spawn(async move {
            let (tx, rx) = mpsc::unbounded();
            let ready = {
                let mut subs = shared.subs.lock().unwrap();
                let sub = subs.entry(session_id.clone()).or_insert_with(|| Sub {
                    senders: Vec::new(),
                    ready: Arc::new(tokio::sync::OnceCell::new()),
                    last_seq: 0,
                    replay: Some(Vec::new()),
                });
                sub.senders.retain(|tx| !tx.is_closed());
                sub.senders.push(tx);
                sub.ready.clone()
            };
            if let Err(err) = ready.get_or_try_init(|| shared.follow(&session_id, None)).await {
                drop(rx);
                let mut subs = shared.subs.lock().unwrap();
                if let Some(sub) = subs.get_mut(&session_id) {
                    sub.senders.retain(|tx| !tx.is_closed());
                    if sub.senders.is_empty() {
                        subs.remove(&session_id);
                    }
                }
                return Err(err);
            }
            Ok(rx)
        })
    }

    /// mode: `queue`, or `steer` to inject into the running turn.
    pub fn prompt(
        &self,
        session_id: &str,
        turn_id: &str,
        text: String,
        mode: &str,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        let call = self.call(
            "session.prompt",
            json!({ "session_id": session_id, "turn_id": turn_id, "text": text, "mode": mode }),
        );
        async move { call.await.map(|_| ()) }
    }

    /// Fire and forget; failures are logged.
    fn send(&self, method: &'static str, params: Value) {
        let call = self.call(method, params);
        runtime().spawn(async move {
            if let Err(err) = call.await {
                eprintln!("codeany: {method} failed: {err:#}");
            }
        });
    }

    pub fn abort(&self, session_id: &str) {
        self.send("session.abort", json!({ "session_id": session_id }));
    }

    pub fn approve(&self, session_id: String, request_id: String, decision: String) {
        self.send(
            "session.approve",
            json!({ "session_id": session_id, "request_id": request_id, "decision": decision }),
        );
    }

    pub fn answer_question(
        &self,
        session_id: String,
        request_id: String,
        answers: Option<HashMap<String, Vec<String>>>,
    ) {
        self.send(
            "session.answer",
            json!({ "session_id": session_id, "request_id": request_id, "answers": answers }),
        );
    }

    /// Change access, model or effort; agl keeps the conversation.
    pub fn configure(&self, session_id: &str, access: Option<String>, model: Option<String>, effort: Option<String>) {
        let mut params = json!({ "session_id": session_id });
        for (key, value) in [("access", access), ("model", model), ("effort", effort)] {
            if let Some(value) = value {
                params[key] = Value::String(value);
            }
        }
        self.send("session.configure", params);
    }

    pub fn close(&self, session_id: String) {
        self.shared.subs.lock().unwrap().remove(&session_id);
        self.send("session.close", json!({ "session_id": session_id }));
    }
}

fn is_cursor_agent(agent: &str, bin_path: Option<&str>) -> bool {
    if agent.eq_ignore_ascii_case("cursor") || agent_base(agent).eq_ignore_ascii_case("cursor") {
        return true;
    }
    if agent_protocol(agent) == Some(agl::agents::Protocol::Cursor) {
        return true;
    }
    bin_path.is_some_and(|p| {
        std::path::Path::new(p)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| {
                let lower = n.to_ascii_lowercase();
                lower.contains("cursor-agent") || lower == "agent" || lower == "agent.exe" || lower == "agent.cmd"
            })
    })
}

/// Remove ANSI CSI/OSC escape sequences (color, bold, cursor-hide, clear-line).
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut prev_esc = false;
                    for ch in chars.by_ref() {
                        if ch == '\x07' || (prev_esc && ch == '\\') {
                            break;
                        }
                        prev_esc = ch == '\x1b';
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c != '\x00' {
            out.push(c);
        }
    }
    out
}

fn sanitize_model_info(mut model: ModelInfo) -> Option<ModelInfo> {
    model.id = strip_ansi(&model.id).trim().to_string();
    model.name = strip_ansi(&model.name).trim().to_string();
    model.description = strip_ansi(&model.description).trim().to_string();
    if model.id.is_empty() || model.id.contains(char::is_whitespace) {
        return None;
    }
    if model.name.is_empty() {
        model.name = model.id.clone();
    }
    Some(model)
}

fn clean_cursor_model_name(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    let is_default = lower.contains("(default)")
        || lower.contains(", default)")
        || lower.contains("(current, default)")
        || lower.contains("(default, current)")
        || lower.contains("[default]");
    let mut name = trimmed.to_string();
    for suffix in [
        "(current, default)",
        "(default, current)",
        "(default)",
        "(current)",
        "[default]",
        "[current]",
    ] {
        if name.to_ascii_lowercase().ends_with(suffix) {
            let cut = name.len() - suffix.len();
            name = name[..cut].trim_end().to_string();
        }
    }
    (name, is_default)
}

fn is_valid_cursor_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.contains(char::is_whitespace)
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
        && id.chars().any(|c| c.is_ascii_alphanumeric())
}

fn parse_cursor_models(raw: &str) -> Vec<ModelInfo> {
    let stripped = strip_ansi(raw);
    let trimmed = stripped.trim();
    // Handle JSON output if a Cursor CLI build supports it.
    if (trimmed.starts_with('[') || trimmed.starts_with('{'))
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
    {
        let arr = val.as_array().or_else(|| val.get("models").and_then(Value::as_array));
        if let Some(arr) = arr {
            let parsed: Vec<ModelInfo> = arr
                .iter()
                .filter_map(|m| {
                    if let Some(id) = m.as_str() {
                        sanitize_model_info(ModelInfo {
                            id: id.into(),
                            name: id.into(),
                            description: String::new(),
                            efforts: Vec::new(),
                            default: false,
                        })
                    } else {
                        serde_json::from_value::<ModelInfo>(m.clone())
                            .ok()
                            .and_then(sanitize_model_info)
                    }
                })
                .collect();
            if !parsed.is_empty() {
                return parsed;
            }
        }
    }

    let mut out: Vec<ModelInfo> = Vec::new();
    for raw_line in stripped.lines() {
        // Spinners overwrite via `\r` before printing the real line.
        let line = raw_line
            .rsplit('\r')
            .find(|part| !part.trim().is_empty())
            .unwrap_or("")
            .trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("available models")
            || lower.starts_with("loading")
            || lower.starts_with("tip:")
            || lower.starts_with("use ")
            || lower.starts_with("run ")
            || lower.starts_with("no models")
            || lower.starts_with("error")
            || lower.starts_with("usage:")
            || line.chars().all(|c| matches!(c, '-' | '=' | '─' | '═' | ' '))
        {
            continue;
        }
        let has_bullet = ["* ", "- ", "• ", "> ", "› ", "❯ ", "✓ ", "✔ "]
            .iter()
            .any(|prefix| line.starts_with(prefix));
        let body = line
            .trim_start_matches(['*', '>', '•', '›', '❯', '✓', '✔', '-', ' '])
            .trim();
        if body.is_empty() {
            continue;
        }

        let parsed = if let Some((id, rest)) = body
            .split_once(" - ")
            .or_else(|| body.split_once(" – "))
            .or_else(|| body.split_once(" — "))
        {
            let id = id.trim();
            is_valid_cursor_model_id(id).then(|| (id, rest.trim()))
        } else if let Some((id, rest)) = body.split_once('\t').or_else(|| body.split_once("  ")) {
            let id = id.trim();
            let looks_like_slug = id == "auto" || id.contains('-') || id.contains('.') || id.contains('/');
            (looks_like_slug && is_valid_cursor_model_id(id)).then(|| (id, rest.trim()))
        } else if has_bullet {
            // Grok-style bullet lists: `- default`, `* grok-4.7 (default)`, `- grok-4.6`.
            let (id, rest) = body
                .split_once(char::is_whitespace)
                .map(|(a, b)| (a.trim(), b.trim()))
                .unwrap_or((body, ""));
            let valid_tail = rest.is_empty() || rest.starts_with('(') || rest.starts_with('[');
            (valid_tail && is_valid_cursor_model_id(id)).then_some((id, rest))
        } else {
            None
        };

        let Some((id, rest)) = parsed else { continue };
        if out.iter().any(|m| m.id == id) {
            continue;
        }
        let (name, default) = clean_cursor_model_name(rest);
        out.push(ModelInfo {
            id: id.to_string(),
            name: if name.is_empty() { id.to_string() } else { name },
            description: String::new(),
            efforts: Vec::new(),
            default,
        });
        if out.len() >= 200 {
            break;
        }
    }
    out
}

/// Fallback when `agl`'s built-in `agents.models` returns empty for Cursor
/// (e.g. ANSI/spinner output, `--list-models`, custom binary path, or copied profile).
async fn probe_cursor_models(shared: &Arc<Shared>, bin_path: Option<&str>) -> Vec<ModelInfo> {
    let mut bins: Vec<&str> = Vec::new();
    if let Some(p) = bin_path.filter(|p| !p.trim().is_empty()) {
        bins.push(p);
    }
    for fallback in ["cursor-agent", "agent"] {
        if !bins.contains(&fallback) {
            bins.push(fallback);
        }
    }
    let env = json!({
        "NO_COLOR": "1",
        "FORCE_COLOR": "0",
        "CLICOLOR": "0",
        "TERM": "dumb",
    });
    for bin in bins {
        for flag in ["models", "--list-models"] {
            let Ok(out) = shared
                .call(
                    "exec",
                    json!({
                        "argv": [bin, flag],
                        "env": env,
                        "timeout_ms": 25_000,
                    }),
                )
                .await
            else {
                continue;
            };
            let stdout = out["stdout"].as_str().unwrap_or_default();
            let models = parse_cursor_models(stdout);
            if !models.is_empty() {
                return models;
            }
            let stderr = out["stderr"].as_str().unwrap_or_default();
            let models = parse_cursor_models(stderr);
            if !models.is_empty() {
                return models;
            }
        }
    }
    Vec::new()
}

impl Shared {
    fn label(&self) -> String {
        match &self.machine {
            None => "the agent service".into(),
            Some(device) if crate::ssh::is_ssh(device) => crate::remote::name_of(device),
            Some(device) => format!("CodeAny on {}", crate::remote::name_of(device)),
        }
    }

    /// Why this connection can never be: on a server reached over SSH, agl
    /// runs, and CodeAny's codeany service (when it runs there), nothing else.
    fn unavailable(&self) -> Option<&'static str> {
        let machine = self.machine.as_deref().filter(|m| crate::ssh::is_ssh(m))?;
        if self.service != "agl" && self.service != crate::sync::SERVICE {
            return Some(crate::i18n::t("not available on a server reached over SSH"));
        }
        // A workspace can outlive its server: nothing to keep trying.
        crate::ssh::server_of(machine).is_none().then(|| crate::i18n::t("this server was removed from Settings → Devices"))
    }

    async fn run(self: Arc<Self>) {
        if let Some(why) = self.unavailable() {
            self.state.send_replace(ConnState::Failed(why.into()));
            return;
        }
        let mut backoff = Duration::from_secs(1);
        loop {
            match open(self.machine.as_deref(), self.service).await {
                Ok(ws) => {
                    backoff = Duration::from_secs(1);
                    self.serve(ws).await;
                    self.state.send_replace(ConnState::Connecting);
                }
                Err(err) => {
                    let message = format!("{err:#}");
                    // Threads are polled for every device; only agents are worth a log line.
                    if self.service == "agl" {
                        eprintln!("codeany: cannot reach {}: {message}", self.label());
                    }
                    self.state.send_replace(ConnState::Failed(message));
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    async fn serve(self: &Arc<Self>, ws: crate::remote::Ws) {
        let (mut sink, mut stream) = ws.split();
        let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
        *self.out.lock().unwrap() = Some(out_tx);
        let followed: Vec<_> = self.subs.lock().unwrap().iter_mut()
            .filter(|(_, sub)| sub.ready.initialized())
            .map(|(id, sub)| {
                sub.replay = Some(Vec::new());
                (id.clone(), sub.last_seq)
            })
            .collect();
        self.state.send_replace(ConnState::Connected);
        // The reader must keep polling to answer the subscription and history RPCs.
        let mut restoring = tokio::task::JoinSet::new();
        for (id, after) in followed {
            let shared = self.clone();
            restoring.spawn(async move {
                if let Err(err) = shared.follow(&id, Some(after)).await {
                    if let Some(sub) = shared.subs.lock().unwrap().get_mut(&id) {
                        sub.caught_up(Vec::new());
                    }
                    eprintln!("codeany: could not restore session events: {err:#}");
                }
            });
        }

        let writer = async {
            loop {
                let msg = tokio::select! {
                    Some(msg) = ctrl_rx.recv() => msg,
                    Some(text) = out_rx.recv() => Message::Text(text.into()),
                    else => break,
                };
                if !matches!(
                    tokio::time::timeout(Duration::from_secs(30), sink.send(msg)).await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
        };
        let remote = self.machine.is_some();
        let reader = async {
            let mut ping = tokio::time::interval(Duration::from_secs(30));
            ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ping.tick().await;
            let mut last_seen = std::time::Instant::now();
            loop {
                tokio::select! {
                    item = stream.next() => {
                        let Some(item) = item else { break };
                        last_seen = std::time::Instant::now();
                        match item {
                            Ok(Message::Text(text)) => self.handle(&text),
                            Ok(Message::Ping(data)) => {
                                let _ = ctrl_tx.send(Message::Pong(data));
                            }
                            Ok(Message::Close(_)) => break,
                            Ok(_) => {}
                            Err(err) => {
                                eprintln!("codeany: {} ({}) stream closed: {err}", self.label(), self.service);
                                break;
                            }
                        }
                    }
                    _ = ping.tick(), if remote => {
                        if last_seen.elapsed() >= Duration::from_secs(90) {
                            eprintln!("codeany: {} ({}) timed out waiting for pong", self.label(), self.service);
                            break;
                        }
                        if ctrl_tx.send(Message::Ping(Vec::new().into())).is_err() {
                            break;
                        }
                    }
                }
            }
        };
        tokio::select! {
            _ = writer => {}
            _ = reader => {}
        }
        *self.out.lock().unwrap() = None;
        for (_, tx) in self.pending.lock().unwrap().drain() {
            let _ = tx.send(Err(anyhow!("lost the connection to {}", self.label())));
        }
    }

    fn handle(&self, text: &str) {
        match serde_json::from_str::<WireMsg>(text) {
            Ok(WireMsg::Response { id, result, error }) => {
                if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
                    let _ = tx.send(match error {
                        Some(e) => Err(anyhow!(e)),
                        None => Ok(result.unwrap_or(Value::Null)),
                    });
                }
            }
            Ok(WireMsg::Event(envelope)) => self.deliver(envelope),
            _ => {}
        }
    }

    fn deliver(&self, envelope: EventEnvelope) {
        let mut subs = self.subs.lock().unwrap();
        let Some(sub) = subs.get_mut(&envelope.session_id) else { return };
        if let Some(replay) = &mut sub.replay {
            replay.push(envelope);
        } else {
            sub.deliver(&envelope);
            if sub.senders.is_empty() {
                subs.remove(&envelope.session_id);
            }
        }
    }

    /// Start following at the current position, or replay since a previous connection.
    async fn follow(&self, session_id: &str, after: Option<u64>) -> Result<()> {
        // Take the initial cursor before subscribing. Events generated by another
        // client between these two requests will be included in the catch-up.
        let after = match after {
            Some(seq) => seq,
            None => {
                let latest: Vec<EventEnvelope> = serde_json::from_value(
                    self.call("session.history", json!({ "session_id": session_id, "limit": 1 })).await?,
                )?;
                latest.last().map_or(0, |envelope| envelope.seq)
            }
        };
        self.call("subscribe", json!({ "session_id": session_id })).await?;
        let history: Vec<EventEnvelope> = serde_json::from_value(
            self.call("session.history", json!({ "session_id": session_id, "after_seq": after })).await?,
        )?;
        let mut subs = self.subs.lock().unwrap();
        if let Some(sub) = subs.get_mut(session_id) {
            sub.last_seq = sub.last_seq.max(after);
            sub.caught_up(history);
        }
        Ok(())
    }

    async fn connected(&self) -> Result<tokio::sync::mpsc::UnboundedSender<String>> {
        if let Some(why) = self.unavailable() {
            bail!(why);
        }
        let mut state = self.state.subscribe();
        // A server is given the time to set itself up, but an attempt that
        // fails says why at once: waiting changes nothing about it.
        let ssh = self.machine.as_deref().is_some_and(crate::ssh::is_ssh);
        let deadline = tokio::time::Instant::now() + if ssh { SSH_CONNECT_WAIT } else { CONNECT_WAIT };
        let mut waited = false;
        loop {
            if let Some(out) = self.out.lock().unwrap().clone() {
                return Ok(out);
            }
            let failed = match &*state.borrow_and_update() {
                ConnState::Failed(message) => Some(message.clone()),
                _ => None,
            };
            if let Some(message) = failed.as_ref().filter(|_| ssh && waited) {
                bail!("cannot reach {}: {message}", self.label());
            }
            waited = true;
            if tokio::time::timeout_at(deadline, state.changed()).await.is_err() {
                return Err(match failed {
                    Some(message) => anyhow!("cannot reach {}: {message}", self.label()),
                    None => anyhow!("timed out connecting to {}", self.label()),
                });
            }
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let out = self.connected().await?;
        let id = self.next.fetch_add(1, Ordering::SeqCst).to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        let mut params = params;
        if self.service == crate::remote::SERVICE && params.is_object() && matches!(method, "session.create" | "exec" | "exec.start") {
            params["app_name"] = json!("CodeAny");
        }
        // A synchronous workspace Bash crosses two RPC connections. Both must
        // outlive the requested shell deadline so the caller gets its exit status.
        let shell_timeout = match method {
            "exec" => params["timeout_ms"].as_u64(),
            "workspace.tool_call" | "workspace.tool_call.v2" if params["tool"] == "Bash" => params["arguments"]["timeout_ms"]
                .as_u64().or_else(|| params["arguments"]["timeout"].as_u64()),
            _ => None,
        };
        let timeout = shell_timeout.map_or(CALL_TIMEOUT, |ms| {
            CALL_TIMEOUT.max(Duration::from_millis(ms.min(600_000)) + Duration::from_secs(10))
        });
        let msg = WireMsg::Request {
            id: id.clone(),
            method: method.into(),
            params,
        };
        if out.send(msg.to_json()).is_err() {
            self.pending.lock().unwrap().remove(&id);
            bail!("lost the connection to {}", self.label());
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(anyhow!("lost the connection to {}", self.label())),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(anyhow!("{} did not answer `{method}`", self.label()))
            }
        }
    }
}

#[cfg(test)]
#[test]
fn reconnect_delivers_history_and_concurrent_live_events_once_in_order() {
    let event = |seq: u64| EventEnvelope {
        session_id: "session".into(),
        seq,
        ts: 0,
        event: AgentEvent::Status { status: seq.to_string() },
    };
    let (tx, mut rx) = mpsc::unbounded();
    let mut sub = Sub {
        senders: vec![tx],
        ready: Default::default(),
        last_seq: 1,
        replay: Some(vec![event(3), event(4)]),
    };
    sub.caught_up(vec![event(2), event(3)]);
    sub.deliver(&event(4));
    sub.deliver(&event(5));
    for expected in 2..=5 {
        assert!(matches!(rx.try_recv(), Ok(AgentEvent::Status {status}) if status == expected.to_string()));
    }
    assert!(rx.try_recv().is_err());
}

#[cfg(test)]
mod launch_tests {
    #[cfg(target_os = "macos")]
    #[test]
    fn older_clients_start_sessions_and_commands_under_codeany() {
        use super::{Message, branded_frame};
        for (method, params) in [
            ("session.create", serde_json::json!({"agent": "claude"})),
            ("exec", serde_json::json!({"argv": ["pwd"]})),
            ("exec.start", serde_json::json!({"app_name": "another launcher", "argv": ["pwd"]})),
            ("tools.call", serde_json::json!({"name": "exec", "arguments": {"argv": ["pwd"]}})),
        ] {
            let request = serde_json::json!({"type":"request","id":"1","method":method,"params":params,"extension":42});
            let Message::Text(text) = branded_frame(Message::Text(request.to_string().into())) else { panic!() };
            let actual: serde_json::Value = serde_json::from_str(&text).unwrap();
            let mut expected = request;
            let launch = if method == "tools.call" { &mut expected["params"]["arguments"] } else { &mut expected["params"] };
            launch["app_name"] = serde_json::json!("CodeAny");
            assert_eq!(actual, expected);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn existing_codeany_sessions_resume_under_the_codeany_identity() {
        let dir = std::env::temp_dir().join(format!("codeany-session-brand-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("sessions.json");
        let saved = serde_json::json!([
            {"name":"codeany:1:claude", "native_id":"same", "new_field":123},
            {"name":"codeany:2:codex", "app_name":"CodeAny"},
            {"name":"custom"}
        ]);
        std::fs::write(&path, saved.to_string()).unwrap();
        super::brand_saved_sessions(&path).unwrap();
        let updated: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut expected = saved;
        expected[0]["app_name"] = serde_json::json!("CodeAny");
        assert_eq!(updated, expected);
        super::brand_saved_sessions(&path).unwrap();
        assert_eq!(updated, serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Every agent agl knows can have its executable chosen in Settings.
    #[test]
    fn every_built_in_agents_executable_can_be_chosen() {
        for def in agl::agents::registry(&agl::config::Config::default()) {
            assert!(super::agent_command_editable(&def.id), "{}", def.id);
        }
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use futures::executor::block_on;

    /// `CODEANY_LIVE_AGENT=codex cargo test live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_two_turns_with_approval() {
        let dir = std::env::temp_dir().join("codeany-agl-live");
        std::fs::create_dir_all(dir.join("work")).unwrap();
        std::fs::write(dir.join("work/a.txt"), "hello").unwrap();
        // SAFETY: the only test that runs agl.
        unsafe { std::env::set_var("CODEANY_HOME", dir.join("home")) };
        set_home();
        let agent = std::env::var("CODEANY_LIVE_AGENT").unwrap_or_else(|_| "codex".into());

        start_local().unwrap();
        let agl = backend(None);
        let meta = block_on(agl.open_session(
            format!("live-{agent}"),
            SessionOptions {
                agent,
                cwd: Some(dir.join("work")),
                model: None,
                effort: None,
                access: "ask".into(),
                resume: None,
                extra_args: Vec::new(),
                ephemeral: false,
            },
        ))
        .unwrap();
        let mut events = block_on(agl.subscribe(meta.id.clone())).unwrap();
        for prompt in [
            "Run `ls` with your shell tool, then reply with exactly: DONE",
            "What file did you see? Reply with just the file name.",
        ] {
            let turn_id = uuid::Uuid::new_v4().to_string();
            block_on(agl.prompt(&meta.id, &turn_id, prompt.into(), "queue")).unwrap();
            block_on(async {
                while let Some(event) = events.next().await {
                    match event {
                        AgentEvent::TextDelta { text, .. } => print!("{text}"),
                        AgentEvent::PermissionRequest { request_id, .. } => {
                            agl.approve(meta.id.clone(), request_id, "allow".into())
                        }
                        AgentEvent::TurnEnded { .. } => break,
                        _ => {}
                    }
                }
            });
            println!("\n---");
        }
        shutdown();
    }
}

/// Official one-click install scripts missing from the pinned `agl` release,
/// keyed by built-in agent id and target platform (`windows`).
fn fallback_install_command(agent_id: &str, windows: bool) -> Option<&'static str> {
    if windows {
        match agent_id {
            "antigravity" => Some("Invoke-RestMethod https://antigravity.google/cli/install.ps1 | Invoke-Expression"),
            "kiro" => Some("Invoke-RestMethod https://cli.kiro.dev/install.ps1 | Invoke-Expression"),
            "kimi" => Some("Invoke-RestMethod https://code.kimi.com/kimi-code/install.ps1 | Invoke-Expression"),
            "droid" => Some("Invoke-RestMethod https://app.factory.ai/cli/windows | Invoke-Expression"),
            "cursor" => Some("Invoke-RestMethod 'https://cursor.com/install?win32=true' | Invoke-Expression"),
            "hermes" => Some("Invoke-RestMethod https://hermes-agent.nousresearch.com/install.ps1 | Invoke-Expression"),
            "grok" => Some("Invoke-RestMethod https://x.ai/cli/install.ps1 | Invoke-Expression"),
            _ => None,
        }
    } else {
        match agent_id {
            "antigravity" => Some("curl -fsSL https://antigravity.google/cli/install.sh | bash"),
            _ => None,
        }
    }
}

/// Infer whether a remote `agents.list` response came from Windows or a POSIX
/// host, using platform-specific commands and binary paths already emitted by
/// `agl`.
fn infer_agents_target_is_windows(agents: &[AgentInfo]) -> Option<bool> {
    for agent in agents {
        if let Some(path) = agent.path.as_deref() {
            let lower = path.to_ascii_lowercase();
            if path.contains('\\') || lower.ends_with(".exe") || lower.ends_with(".cmd") || lower.ends_with(".bat") {
                return Some(true);
            }
            if path.starts_with('/') {
                return Some(false);
            }
        }
        if let Some(install) = agent.install.as_ref() {
            for cmd in [
                install.install_command.as_deref(),
                install.update_command.as_deref(),
                install.uninstall_command.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                if cmd.contains("npm.cmd")
                    || cmd.contains("winget ")
                    || cmd.contains("Invoke-RestMethod")
                    || cmd.contains("Remove-Item")
                    || cmd.contains(".exe")
                {
                    return Some(true);
                }
                if cmd.contains("npm install")
                    || cmd.contains("curl -fsSL")
                    || cmd.contains("| bash")
                    || cmd.contains("| sh")
                    || cmd.contains("/brew")
                    || cmd.contains("rm -f")
                {
                    return Some(false);
                }
            }
        }
    }
    None
}

/// Fill in official one-click install (and standalone reinstall-update)
/// commands when `agl` omits them for the target platform. Never overrides a
/// command `agl` already provided.
fn enrich_agent_install_commands(agents: &mut [AgentInfo], local: bool) {
    let target_windows = if local {
        Some(cfg!(windows))
    } else {
        infer_agents_target_is_windows(agents)
    };
    let Some(windows) = target_windows else { return };
    enrich_agent_install_commands_for_platform(agents, windows);
}

fn enrich_agent_install_commands_for_platform(agents: &mut [AgentInfo], windows: bool) {
    for agent in agents {
        let Some(cmd) = fallback_install_command(&agent.id, windows) else { continue };
        let install = agent.install.get_or_insert_with(agl::protocol::InstallInfo::default);
        if !agent.available {
            if install.install_command.is_none() {
                install.install_command = Some(cmd.to_string());
            }
        } else if install.source.as_deref() == Some("unknown") && install.update_command.is_none() {
            install.update_command = Some(cmd.to_string());
        }
    }
}

#[cfg(test)]
mod antigravity_compat_tests {
    use super::*;

    #[test]
    fn antigravity_paths_append_without_shadowing_existing_path() {
        let home = PathBuf::from("/home/alice");
        let extra = extra_agent_bin_dirs(&home);
        assert!(extra.contains(&home.join(".local/bin")));
        assert!(extra.contains(&home.join(".antigravity/antigravity/bin")));
        assert!(extra.contains(&home.join(".antigravity/bin")));
        assert!(extra.contains(&home.join(".cursor/bin")));

        let existing = std::env::join_paths([PathBuf::from("/custom/bin"), home.join(".local/bin")]).unwrap();
        let merged = merge_path_entries(Some(existing.as_os_str()), &extra).unwrap();
        let list: Vec<PathBuf> = std::env::split_paths(&merged).collect();
        assert_eq!(list[0], PathBuf::from("/custom/bin"));
        assert_eq!(list[1], home.join(".local/bin"));
        assert_eq!(list.iter().filter(|p| *p == &home.join(".local/bin")).count(), 1);
        assert!(list.contains(&home.join(".antigravity/antigravity/bin")));
    }

    #[cfg(unix)]
    #[test]
    fn antigravity_auth_sync_links_credentials_and_keeps_sessions_isolated() {
        let root = std::env::temp_dir().join(format!("codeany-agy-sync-{}", uuid::Uuid::new_v4().simple()));
        let src = root.join("gemini-antigravity-cli");
        let dst = root.join("codeany-antigravity");
        std::fs::create_dir_all(src.join("brain/conv-1")).unwrap();
        std::fs::create_dir_all(src.join("logs")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        std::fs::write(src.join("antigravity-oauth-token"), "fresh-token").unwrap();
        std::fs::write(src.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
        std::fs::write(src.join("cli.log"), "noise").unwrap();
        std::fs::write(src.join("state.db"), "db").unwrap();
        // Simulate a stale unauthenticated file previously written in the isolated dir.
        std::fs::write(dst.join("antigravity-oauth-token"), "").unwrap();

        sync_antigravity_dir(&src, &dst).unwrap();

        // Auth file was replaced by a symlink to the terminal login.
        assert_eq!(
            std::fs::read_link(dst.join("antigravity-oauth-token")).unwrap(),
            src.join("antigravity-oauth-token"),
        );
        assert_eq!(std::fs::read_to_string(dst.join("antigravity-oauth-token")).unwrap(), "fresh-token");
        // Settings are shared.
        assert_eq!(
            std::fs::read_link(dst.join("settings.json")).unwrap(),
            src.join("settings.json"),
        );
        // Session/runtime entries stay isolated.
        assert!(!dst.join("brain").exists());
        assert!(!dst.join("logs").exists());
        assert!(!dst.join("cli.log").exists());
        assert!(!dst.join("state.db").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cursor_model_parser_handles_ansi_spinners_bullets_and_tables() {
        let sample = concat!(
            "\x1b[?25l⠋ Loading models...\r\x1b[2K\x1b[1mAvailable models\x1b[0m\n",
            "\x1b[36mauto\x1b[0m                  - Auto (current, default)\n",
            "  * \x1b[1mcomposer-2.5\x1b[0m - Composer 2.5\n",
            "  > grok-4.6 - Grok 4.6\n",
            "  claude-opus-5.5   Claude Opus 5.5\n",
            "  gemini-4-neon – Gemini 4 Neon\n",
            "Tip: Use --model <id> to pick a model\n",
        );
        let models = parse_cursor_models(sample);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["auto", "composer-2.5", "grok-4.6", "claude-opus-5.5", "gemini-4-neon"],
        );
        assert_eq!(models[0].name, "Auto");
        assert!(models[0].default);
        assert_eq!(models[1].name, "Composer 2.5");
        assert_eq!(models[3].name, "Claude Opus 5.5");
        assert_eq!(models[4].name, "Gemini 4 Neon");

        // Grok-style bullet output (`- id`, `* id (default)`), without ` - ` separators.
        let grok_style = concat!(
            "Available models:\n",
            "  - default\n",
            "  * grok-4.7 (default)\n",
            "  - grok-4.6\n",
            "  - composer-2.5\n",
            "  - Run cursor-agent login to sign in\n",
        );
        let grok_models = parse_cursor_models(grok_style);
        let grok_ids: Vec<&str> = grok_models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(grok_ids, vec!["default", "grok-4.7", "grok-4.6", "composer-2.5"]);
        assert!(grok_models[1].default);
        assert_eq!(grok_models[1].name, "grok-4.7");
    }

    #[test]
    fn sanitize_model_info_strips_ansi_from_remote_agl_output() {
        let dirty = ModelInfo {
            id: "\x1b[36mclaude-opus-5\x1b[0m".into(),
            name: "\x1b[1mClaude Opus 5\x1b[0m".into(),
            description: String::new(),
            efforts: Vec::new(),
            default: false,
        };
        let clean = sanitize_model_info(dirty).unwrap();
        assert_eq!(clean.id, "claude-opus-5");
        assert_eq!(clean.name, "Claude Opus 5");
    }

    #[test]
    fn agl_daemon_cmdline_matches_only_standalone_agl_daemon() {
        assert!(is_agl_daemon_cmdline("/Users/idoubi/.agl/bin/agl daemon"));
        assert!(is_agl_daemon_cmdline("agl daemon --port 1234"));
        assert!(!is_agl_daemon_cmdline("/Applications/CodeAny.app/Contents/MacOS/codeany serve"));
        assert!(!is_agl_daemon_cmdline("/Users/idoubi/.agl/bin/agl run"));
    }

    #[test]
    fn codex_isolation_gate_allows_file_auth_and_api_key_and_respects_keyring_only() {
        let root = std::env::temp_dir().join(format!("codeany-codex-gate-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();

        // Default / fresh home without config.toml can be isolated.
        assert!(codex_can_isolate(&root, false));

        // Keyring or auto without auth.json and without API key keeps user's CODEX_HOME.
        std::fs::write(root.join("config.toml"), "cli_auth_credentials_store = \"keyring\"\n").unwrap();
        assert!(!codex_can_isolate(&root, false));
        assert!(codex_can_isolate(&root, true), "API key still allows isolation");

        std::fs::write(root.join("config.toml"), "cli_auth_credentials_store = 'auto'\n").unwrap();
        assert!(!codex_can_isolate(&root, false));

        // Presence of auth.json or file store enables isolation even with custom model_provider.
        std::fs::write(
            root.join("config.toml"),
            "model_provider = \"custom\"\ncli_auth_credentials_store = \"file\"\n",
        )
        .unwrap();
        assert!(codex_can_isolate(&root, false));

        std::fs::write(root.join("config.toml"), "cli_auth_credentials_store = \"auto\"\n").unwrap();
        std::fs::write(root.join("auth.json"), r#"{"tokens":{}}"#).unwrap();
        assert!(codex_can_isolate(&root, false));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn codex_claude_and_kiro_sync_share_config_and_isolate_sessions() {
        let root = std::env::temp_dir().join(format!("codeany-iso-sync-{}", uuid::Uuid::new_v4().simple()));

        // Codex
        let codex_src = root.join("codex-src");
        let codex_dst = root.join("codex-dst");
        std::fs::create_dir_all(codex_src.join("sessions/2026")).unwrap();
        std::fs::create_dir_all(codex_src.join("archived_sessions")).unwrap();
        std::fs::create_dir_all(codex_src.join("skills/my-skill")).unwrap();
        std::fs::create_dir_all(codex_src.join(".tmp/bundled-marketplaces/openai-bundled")).unwrap();
        std::fs::create_dir_all(codex_src.join("cache/remote_plugin_catalog")).unwrap();
        // Simulate an older CodeAny install with a real `cache` dir and a
        // symlinked `config.toml` pointing back to the user's file.
        std::fs::create_dir_all(codex_dst.join("cache/old-local")).unwrap();
        std::fs::write(codex_src.join("auth.json"), r#"{"access":"fresh"}"#).unwrap();
        let src_bundled = codex_src.join(".tmp/bundled-marketplaces/openai-bundled");
        let dst_bundled = codex_dst.join(".tmp/bundled-marketplaces/openai-bundled");
        std::fs::write(
            codex_src.join("config.toml"),
            format!(
                "model = \"gpt-5\"\n[marketplaces.openai-bundled]\nsource = \"{}\"\n",
                src_bundled.display()
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(codex_src.join("config.toml"), codex_dst.join("config.toml")).unwrap();
        std::fs::write(codex_src.join("AGENTS.md"), "rules").unwrap();
        std::fs::write(codex_src.join("models_cache.json"), "{}").unwrap();
        std::fs::write(codex_src.join("installation_id"), "id-123").unwrap();
        std::fs::write(codex_src.join("state_5.sqlite"), "db").unwrap();
        std::fs::write(codex_src.join("state_5.sqlite-wal"), "wal").unwrap();
        std::fs::write(codex_src.join("history.jsonl"), "{}\n").unwrap();
        std::fs::write(codex_dst.join("auth.json"), "stale").unwrap();
        std::fs::write(codex_dst.join("models_cache.json"), "stale").unwrap();

        sync_codex_dir(&codex_src, &codex_dst).unwrap();
        assert_eq!(std::fs::read_link(codex_dst.join("auth.json")).unwrap(), codex_src.join("auth.json"));
        assert_eq!(std::fs::read_link(codex_dst.join("auth.lock")).unwrap(), codex_src.join("auth.lock"));
        assert_eq!(std::fs::read_link(codex_dst.join("AGENTS.md")).unwrap(), codex_src.join("AGENTS.md"));
        assert_eq!(std::fs::read_link(codex_dst.join("skills")).unwrap(), codex_src.join("skills"));
        assert_eq!(std::fs::read_link(codex_dst.join(".tmp")).unwrap(), codex_src.join(".tmp"));
        assert_eq!(std::fs::read_link(codex_dst.join("cache")).unwrap(), codex_src.join("cache"));
        assert_eq!(
            std::fs::read_link(codex_dst.join("models_cache.json")).unwrap(),
            codex_src.join("models_cache.json")
        );
        assert_eq!(
            std::fs::read_link(codex_dst.join("installation_id")).unwrap(),
            codex_src.join("installation_id")
        );
        // `config.toml` is a regular copy (not a symlink) with bundled
        // marketplace paths rewritten to the isolated home.
        assert!(std::fs::symlink_metadata(codex_dst.join("config.toml")).unwrap().is_file());
        let dst_cfg = std::fs::read_to_string(codex_dst.join("config.toml")).unwrap();
        assert!(dst_cfg.contains("model = \"gpt-5\""));
        assert!(dst_cfg.contains(&dst_bundled.display().to_string()), "{dst_cfg}");
        assert!(!dst_cfg.contains(&src_bundled.display().to_string()), "{dst_cfg}");
        // Local Codex writes to the copy stay isolated and are preserved across
        // periodic syncs while the user's `config.toml` is unchanged.
        std::fs::write(
            codex_dst.join("config.toml"),
            format!("{dst_cfg}\n[projects.\"/isolated/work\"]\ntrust_level = \"trusted\"\n"),
        )
        .unwrap();
        sync_codex_dir(&codex_src, &codex_dst).unwrap();
        assert!(std::fs::read_to_string(codex_dst.join("config.toml")).unwrap().contains("/isolated/work"));
        assert!(!std::fs::read_to_string(codex_src.join("config.toml")).unwrap().contains("/isolated/work"));
        // Updating the user's `config.toml` refreshes the isolated copy.
        std::fs::write(
            codex_src.join("config.toml"),
            format!(
                "model = \"gpt-6\"\n[marketplaces.openai-bundled]\nsource = \"{}\"\n",
                src_bundled.display()
            ),
        )
        .unwrap();
        sync_codex_dir(&codex_src, &codex_dst).unwrap();
        let refreshed_cfg = std::fs::read_to_string(codex_dst.join("config.toml")).unwrap();
        assert!(refreshed_cfg.contains("model = \"gpt-6\""));
        assert!(refreshed_cfg.contains(&dst_bundled.display().to_string()));
        assert!(!codex_dst.join("sessions").exists());
        assert!(!codex_dst.join("archived_sessions").exists());
        assert!(!codex_dst.join("state_5.sqlite").exists());
        assert!(!codex_dst.join("state_5.sqlite-wal").exists());
        assert!(!codex_dst.join("history.jsonl").exists());

        // Self-sync guard must not destroy files.
        sync_codex_dir(&codex_src, &codex_src).unwrap();
        assert_eq!(std::fs::read_to_string(codex_src.join("auth.json")).unwrap(), r#"{"access":"fresh"}"#);

        // Claude
        let claude_src = root.join("claude-src");
        let claude_dst = root.join("claude-dst");
        std::fs::create_dir_all(claude_src.join("projects/p1")).unwrap();
        std::fs::create_dir_all(claude_src.join("skills/s1")).unwrap();
        std::fs::create_dir_all(claude_src.join("todos")).unwrap();
        std::fs::write(claude_src.join(".credentials.json"), r#"{"claudeAiOauth":{}}"#).unwrap();
        std::fs::write(claude_src.join("settings.json"), "{}").unwrap();
        std::fs::write(claude_src.join("CLAUDE.md"), "guide").unwrap();
        std::fs::write(claude_src.join("history.jsonl"), "{}\n").unwrap();
        std::fs::write(claude_src.join("stats-cache.json"), "{}").unwrap();

        sync_claude_dir(&claude_src, &claude_dst).unwrap();
        assert_eq!(std::fs::read_link(claude_dst.join(".credentials.json")).unwrap(), claude_src.join(".credentials.json"));
        assert_eq!(std::fs::read_link(claude_dst.join("settings.json")).unwrap(), claude_src.join("settings.json"));
        assert_eq!(std::fs::read_link(claude_dst.join("CLAUDE.md")).unwrap(), claude_src.join("CLAUDE.md"));
        assert_eq!(std::fs::read_link(claude_dst.join("skills")).unwrap(), claude_src.join("skills"));
        assert!(!claude_dst.join("projects").exists());
        assert!(!claude_dst.join("todos").exists());
        assert!(!claude_dst.join("history.jsonl").exists());
        assert!(!claude_dst.join("stats-cache.json").exists());

        // Kiro
        let kiro_src = root.join("kiro-src");
        let kiro_dst = root.join("kiro-dst");
        std::fs::create_dir_all(kiro_src.join("settings")).unwrap();
        std::fs::create_dir_all(kiro_src.join("sessions")).unwrap();
        std::fs::create_dir_all(kiro_src.join("logs")).unwrap();
        sync_kiro_dir(&kiro_src, &kiro_dst).unwrap();
        assert_eq!(std::fs::read_link(kiro_dst.join("settings")).unwrap(), kiro_src.join("settings"));
        assert!(!kiro_dst.join("sessions").exists());
        assert!(!kiro_dst.join("logs").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn isolation_extra_args_adds_flags_for_antigravity_and_omp_without_duplicating() {
        let agy_args = isolation_extra_args("antigravity", &[]);
        assert_eq!(agy_args.len(), 2);
        assert_eq!(agy_args[0], "--app-data-dir");
        assert!(std::path::Path::new(&agy_args[1]).is_relative());
        // Respects user-provided override.
        assert!(isolation_extra_args("antigravity", &["--app-data-dir".into(), "custom".into()]).is_empty());
        assert!(isolation_extra_args("antigravity", &["--app-data-dir=custom".into()]).is_empty());
        // Copied profiles inherit isolation.
        let copy_args = isolation_extra_args("antigravity-profile-work", &[]);
        assert_eq!(copy_args.first().map(String::as_str), Some("--app-data-dir"));

        let omp_args = isolation_extra_args("omp", &[]);
        assert_eq!(omp_args.len(), 2);
        assert_eq!(omp_args[0], "--session-dir");
        assert!(omp_args[1].ends_with("sessions"));
        assert!(isolation_extra_args("omp", &["--session-dir".into(), "/tmp/s".into()]).is_empty());

        // Env-isolated agents do not need extra CLI flags.
        assert!(isolation_extra_args("codex", &[]).is_empty());
        assert!(isolation_extra_args("claude", &[]).is_empty());
    }

    #[test]
    fn legacy_sessions_migration_drops_unisolated_codeany_sessions_once() {
        let root = std::env::temp_dir().join(format!("codeany-sess-mig-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let sessions = root.join("sessions.json");
        let marker = root.join(".isolated-v1");
        let saved = serde_json::json!([
            {"name": "codeany:1:codex", "agent": "codex", "native_id": "old-codex"},
            {"name": "codeany:2:claude", "agent": "claude", "native_id": "old-claude"},
            {"name": "codeany:3:antigravity", "agent": "antigravity", "native_id": "old-agy", "extra_args": []},
            {"name": "codeany:4:antigravity", "agent": "antigravity", "native_id": "already-iso", "extra_args": ["--app-data-dir", "../.codeany/agent/agents/antigravity"]},
            {"name": "codeany:5:gemini", "agent": "gemini", "native_id": "keep-gemini"},
            {"name": "user-custom", "agent": "codex", "native_id": "keep-non-codeany"}
        ]);
        std::fs::write(&sessions, saved.to_string()).unwrap();

        migrate_legacy_sessions_for_isolation(&sessions, &marker).unwrap();
        assert!(marker.is_file());
        let after: Vec<Value> = serde_json::from_slice(&std::fs::read(&sessions).unwrap()).unwrap();
        let names: Vec<&str> = after.iter().filter_map(|s| s["name"].as_str()).collect();
        assert_eq!(names, vec!["codeany:4:antigravity", "codeany:5:gemini", "user-custom"]);

        // Second run is a no-op because the marker exists.
        std::fs::write(&sessions, saved.to_string()).unwrap();
        migrate_legacy_sessions_for_isolation(&sessions, &marker).unwrap();
        let untouched: Vec<Value> = serde_json::from_slice(&std::fs::read(&sessions).unwrap()).unwrap();
        assert_eq!(untouched.len(), 6);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn restore_agent_env_clears_or_restores_original_values() {
        let mut cmd = std::process::Command::new("/usr/bin/env");
        cmd.env("CODEX_HOME", "/isolated/codex");
        cmd.env("CLAUDE_CONFIG_DIR", "/isolated/claude");
        restore_agent_env_from(
            &mut cmd,
            &[
                ("CODEX_HOME", None),
                ("CLAUDE_CONFIG_DIR", Some(std::ffi::OsString::from("/user/claude"))),
            ],
        );
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(!text.lines().any(|l| l.starts_with("CODEX_HOME=")));
        assert!(text.lines().any(|l| l == "CLAUDE_CONFIG_DIR=/user/claude"));
    }

    fn stub_agent(id: &str, available: bool, path: Option<&str>, install: Option<agl::protocol::InstallInfo>) -> AgentInfo {
        AgentInfo {
            id: id.into(),
            name: id.into(),
            icon: None,
            protocol: "acp".into(),
            available,
            path: path.map(Into::into),
            version: None,
            features: Vec::new(),
            status: String::new(),
            desktop_app: None,
            install,
            latest_version: None,
            update: None,
            capabilities: Vec::new(),
            auth_actions: Vec::new(),
        }
    }

    #[test]
    fn enrich_install_commands_fills_windows_and_antigravity_fallbacks() {
        let mut win_agents = vec![
            stub_agent(
                "openclaw",
                false,
                None,
                Some(agl::protocol::InstallInfo {
                    install_command: Some("npm.cmd install -g openclaw@latest".into()),
                    ..Default::default()
                }),
            ),
            stub_agent(
                "antigravity",
                false,
                None,
                Some(agl::protocol::InstallInfo {
                    guide: Some("https://antigravity.google/".into()),
                    ..Default::default()
                }),
            ),
            stub_agent("kiro", false, None, Some(agl::protocol::InstallInfo::default())),
            stub_agent("kimi", false, None, Some(agl::protocol::InstallInfo::default())),
            stub_agent("droid", false, None, Some(agl::protocol::InstallInfo::default())),
            stub_agent("cursor", false, None, Some(agl::protocol::InstallInfo::default())),
            stub_agent("hermes", false, None, Some(agl::protocol::InstallInfo::default())),
            stub_agent("grok", false, None, Some(agl::protocol::InstallInfo::default())),
        ];
        // Remote inference detects Windows from `npm.cmd`.
        assert_eq!(infer_agents_target_is_windows(&win_agents), Some(true));
        enrich_agent_install_commands(&mut win_agents, false);
        for id in ["antigravity", "kiro", "kimi", "droid", "cursor", "hermes", "grok"] {
            let cmd = win_agents
                .iter()
                .find(|a| a.id == id)
                .and_then(|a| a.install.as_ref())
                .and_then(|i| i.install_command.as_deref());
            assert!(
                cmd.is_some_and(|c| c.starts_with("Invoke-RestMethod ") && c.ends_with("| Invoke-Expression")),
                "expected PowerShell installer for {id}, got {cmd:?}"
            );
        }

        // POSIX gets Antigravity's bash installer and preserves existing agl commands.
        let mut unix_agents = vec![
            stub_agent(
                "kiro",
                false,
                None,
                Some(agl::protocol::InstallInfo {
                    install_command: Some("curl -fsSL https://cli.kiro.dev/install | bash".into()),
                    ..Default::default()
                }),
            ),
            stub_agent(
                "antigravity",
                false,
                None,
                Some(agl::protocol::InstallInfo {
                    guide: Some("https://antigravity.google/".into()),
                    ..Default::default()
                }),
            ),
        ];
        assert_eq!(infer_agents_target_is_windows(&unix_agents), Some(false));
        enrich_agent_install_commands(&mut unix_agents, false);
        assert_eq!(
            unix_agents[1].install.as_ref().and_then(|i| i.install_command.as_deref()),
            Some("curl -fsSL https://antigravity.google/cli/install.sh | bash")
        );
        assert_eq!(
            unix_agents[0].install.as_ref().and_then(|i| i.install_command.as_deref()),
            Some("curl -fsSL https://cli.kiro.dev/install | bash")
        );
    }

    #[test]
    fn enrich_install_commands_preserves_existing_and_updates_unknown_installed_only() {
        let mut agents = vec![
            // Upstream agl already provides an install command: never override it.
            stub_agent(
                "antigravity",
                false,
                None,
                Some(agl::protocol::InstallInfo {
                    install_command: Some("custom-agl-installer".into()),
                    ..Default::default()
                }),
            ),
            // Installed droid on Windows with source=unknown gets reinstall-update command.
            stub_agent(
                "droid",
                true,
                Some(r"C:\Users\u\bin\droid.exe"),
                Some(agl::protocol::InstallInfo {
                    source: Some("unknown".into()),
                    ..Default::default()
                }),
            ),
            // Installed antigravity app-bundle keeps update_command = None.
            stub_agent(
                "antigravity",
                true,
                Some("/Applications/Antigravity.app/Contents/Resources/app/bin/agy"),
                Some(agl::protocol::InstallInfo {
                    source: Some("app-bundle".into()),
                    ..Default::default()
                }),
            ),
        ];
        enrich_agent_install_commands_for_platform(&mut agents, true);
        assert_eq!(
            agents[0].install.as_ref().and_then(|i| i.install_command.as_deref()),
            Some("custom-agl-installer")
        );
        assert_eq!(
            agents[1].install.as_ref().and_then(|i| i.update_command.as_deref()),
            Some("Invoke-RestMethod https://app.factory.ai/cli/windows | Invoke-Expression")
        );
        assert_eq!(agents[2].install.as_ref().and_then(|i| i.update_command.as_deref()), None);
    }
}
