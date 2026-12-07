//! Local `imc` sidecar integration (WeChat iLink + Telegram):
//! - Manages a lazy, zero-orphan `imc sidecar` subprocess bound to an ephemeral
//!   loopback port (`127.0.0.1:0`) with an in-memory bearer token and local
//!   encrypted SQLite database (`~/.codeany/imc.db` + `~/.codeany/imc.key`).
//! - Persists IM channel bindings (mapping each connected `imc` account to a
//!   CodeAny Bot or Group) in CodeAny's unified `integrations` SQLite table
//!   under `provider = "imc"`.
//! - Exposes typed HTTP + SSE client methods and desktop/sync RPC entrypoints.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{LazyLock, Mutex, OnceLock},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use futures::StreamExt as _;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{Mutex as AsyncMutex, Notify},
};
use tokio_util::sync::CancellationToken;

pub const PROVIDER: &str = "imc";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const SIDECAR_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(12);
const WECHAT_POLL_HTTP_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_MEDIA_BYTES: usize = 25 * 1024 * 1024;

#[cfg(windows)]
const BIN_NAME: &str = "imc.exe";
#[cfg(not(windows))]
const BIN_NAME: &str = "imc";

fn default_true() -> bool {
    true
}

fn default_target_kind() -> String {
    "bot".to_string()
}

/// One IM account bound to a local CodeAny Bot or Group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    /// `imc` account id (`acc_…`).
    pub account_id: String,
    /// `"wechat"` or `"telegram"`.
    pub channel: String,
    /// Human-readable label (e.g. `@my_bot` or WeChat external id).
    #[serde(default)]
    pub label: String,
    /// Target CodeAny Bot id (`bot_…`) or Group id (`grp_…`).
    #[serde(default)]
    pub target_id: String,
    /// `"bot"` or `"group"`.
    #[serde(default = "default_target_kind")]
    pub target_kind: String,
    /// When true, only the owner (WeChat scanner or paired Telegram sender) may
    /// drive the bot.
    #[serde(default = "default_true")]
    pub owner_only: bool,
    /// Paired/allowed Telegram sender ids (populated via Start Links).
    #[serde(default)]
    pub allowed_senders: Vec<String>,
    /// Whether inbound/outbound bridging is active for this binding.
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub created_at: u64,
}

/// Persisted in CodeAny's `integrations` SQLite table under `provider = "imc"`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Config {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub binary_path: String,
    #[serde(default)]
    pub bindings: Vec<Binding>,
    /// Most recent active IM `chatId` per `account_id`, used for syncing
    /// desktop-initiated turns back to the active IM chat.
    #[serde(default)]
    pub last_chats: HashMap<String, String>,
    #[serde(skip)]
    pub persisted: bool,
}

impl Config {
    pub fn has_active_bindings(&self) -> bool {
        self.enabled
            && self
                .bindings
                .iter()
                .any(|b| b.enabled && !b.target_id.trim().is_empty())
    }

    pub fn binding_for_account(&self, account_id: &str) -> Option<&Binding> {
        self.bindings.iter().find(|b| b.account_id == account_id)
    }

    pub fn bindings_for_target(&self, target_kind: &str, target_id: &str) -> Vec<Binding> {
        self.bindings
            .iter()
            .filter(|b| b.enabled && b.target_kind == target_kind && b.target_id == target_id)
            .cloned()
            .collect()
    }
}

/// Safe view of `imc` status returned to the desktop UI.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicConfig {
    pub enabled: bool,
    pub binary_found: bool,
    pub binary_path: String,
    pub custom_binary_path: String,
    pub running: bool,
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// One connected IM bot account reported by `imc`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub owner: String,
    pub channel: String,
    #[serde(default)]
    pub external_id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeChatLoginStart {
    pub session_id: String,
    pub qr_code: String,
    pub qr_code_img: String,
    pub expires_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeChatLoginStatus {
    pub status: String,
    #[serde(default)]
    pub account: Option<Account>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramBotInfo {
    pub id: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelegramConnectResult {
    pub account: Account,
    pub bot: TelegramBotInfo,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartLink {
    pub token: String,
    pub url: String,
    pub expires_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboundMedia {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageReq {
    pub account_id: String,
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub format: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<OutboundMedia>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SendMessageResp {
    pub ok: bool,
    #[serde(default)]
    pub sent: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImcEvent {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub created_at: String,
    pub account: EventAccount,
    #[serde(default)]
    pub message: Option<EventMessage>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventAccount {
    pub id: String,
    pub channel: String,
    #[serde(default)]
    pub external_id: String,
    #[serde(default)]
    pub owner: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventMessage {
    pub id: String,
    pub chat_id: String,
    #[serde(default)]
    pub chat_type: String,
    pub sender: EventSender,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub media: Vec<EventMediaRef>,
    #[serde(default)]
    pub link: Option<EventLink>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventSender {
    pub id: String,
    #[serde(default)]
    pub is_owner: bool,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub username: String,
}

impl EventSender {
    pub fn display_name(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.trim().to_string();
        }
        if !self.username.trim().is_empty() {
            return format!("@{}", self.username.trim());
        }
        self.id.clone()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventMediaRef {
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub size: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventLink {
    pub token: String,
    #[serde(default)]
    pub valid: bool,
    #[serde(default)]
    pub data: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Overview {
    pub config: PublicConfig,
    #[serde(default)]
    pub accounts: Vec<Account>,
    #[serde(default)]
    pub bindings: Vec<Binding>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SaveBindingInput {
    pub account_id: String,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub target_id: String,
    #[serde(default = "default_target_kind")]
    pub target_kind: String,
    #[serde(default = "default_true")]
    pub owner_only: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

// ---- Storage helpers --------------------------------------------------------

fn config_from_record(rec: crate::db::IntegrationRecord) -> Config {
    let binary_path = rec.config["binary_path"].as_str().unwrap_or("").to_string();
    let bindings: Vec<Binding> = serde_json::from_value(rec.config["bindings"].clone()).unwrap_or_default();
    let last_chats: HashMap<String, String> =
        serde_json::from_value(rec.config["last_chats"].clone()).unwrap_or_default();
    Config {
        enabled: rec.enabled,
        binary_path,
        bindings,
        last_chats,
        persisted: true,
    }
}

fn persist_config(cfg: &Config) -> Result<()> {
    let db = crate::db::Db::open(&crate::paths::database())
        .context("could not open CodeAny database")?;
    let config = json!({
        "binary_path": cfg.binary_path,
        "bindings": cfg.bindings,
        "last_chats": cfg.last_chats,
    });
    db.save_integration(PROVIDER, cfg.enabled, &config, &json!({}))
        .context("could not save IM Channels integration")?;
    Ok(())
}

pub fn load_config() -> Config {
    if let Ok(db) = crate::db::Db::open(&crate::paths::database())
        && let Some(rec) = db.load_integration(PROVIDER)
    {
        return config_from_record(rec);
    }
    Config::default()
}

pub fn set_enabled(enabled: bool) -> Result<PublicConfig> {
    let mut cfg = load_config();
    cfg.enabled = enabled;
    cfg.persisted = true;
    persist_config(&cfg)?;
    notify_bridge();
    Ok(public_config(&cfg))
}

pub fn save_binary_path(binary_path: String) -> Result<PublicConfig> {
    let mut cfg = load_config();
    cfg.binary_path = binary_path.trim().to_string();
    cfg.persisted = true;
    persist_config(&cfg)?;
    notify_bridge();
    Ok(public_config(&cfg))
}

pub fn upsert_binding(input: SaveBindingInput) -> Result<Config> {
    let account_id = input.account_id.trim();
    if account_id.is_empty() {
        bail!("account_id is required");
    }
    let mut cfg = load_config();
    let now = crate::threads::now_secs();
    let channel = input.channel.trim().to_string();
    let target_id = input.target_id.trim().to_string();
    let target_kind = if input.target_kind == "group" {
        "group".to_string()
    } else {
        "bot".to_string()
    };

    // Enforce at most one account per channel on a given Bot or Group.
    if !target_id.is_empty() && !channel.is_empty() {
        cfg.bindings.retain(|b| {
            b.account_id == account_id
                || !(b.channel == channel
                    && b.target_kind == target_kind
                    && b.target_id == target_id)
        });
    }

    if let Some(existing) = cfg.bindings.iter_mut().find(|b| b.account_id == account_id) {
        if !channel.is_empty() {
            existing.channel = channel;
        }
        if !input.label.trim().is_empty() {
            existing.label = input.label.trim().to_string();
        }
        existing.target_id = target_id;
        existing.target_kind = target_kind;
        existing.owner_only = input.owner_only;
        existing.enabled = input.enabled;
    } else {
        cfg.bindings.push(Binding {
            account_id: account_id.to_string(),
            channel,
            label: input.label.trim().to_string(),
            target_id,
            target_kind,
            owner_only: input.owner_only,
            allowed_senders: Vec::new(),
            enabled: input.enabled,
            created_at: now,
        });
    }
    if !cfg.persisted || !cfg.enabled {
        cfg.enabled = true;
    }
    cfg.persisted = true;
    persist_config(&cfg)?;
    notify_bridge();
    Ok(cfg)
}

pub fn remove_binding(account_id: &str) -> Result<Config> {
    let mut cfg = load_config();
    cfg.bindings.retain(|b| b.account_id != account_id);
    cfg.last_chats.remove(account_id);
    cfg.persisted = true;
    persist_config(&cfg)?;
    notify_bridge();
    Ok(cfg)
}

pub fn add_allowed_sender(account_id: &str, sender_id: &str) -> Result<()> {
    let sender_id = sender_id.trim();
    if sender_id.is_empty() {
        return Ok(());
    }
    let mut cfg = load_config();
    if let Some(b) = cfg.bindings.iter_mut().find(|b| b.account_id == account_id)
        && !b.allowed_senders.iter().any(|s| s == sender_id)
    {
        b.allowed_senders.push(sender_id.to_string());
        cfg.persisted = true;
        persist_config(&cfg)?;
    }
    Ok(())
}

pub fn record_last_chat(account_id: &str, chat_id: &str) {
    if account_id.is_empty() || chat_id.is_empty() {
        return;
    }
    let mut cfg = load_config();
    if cfg.last_chats.get(account_id).map(String::as_str) == Some(chat_id) {
        return;
    }
    cfg.last_chats.insert(account_id.to_string(), chat_id.to_string());
    cfg.persisted = true;
    let _ = persist_config(&cfg);
}

// ---- Binary resolution & sidecar process manager ----------------------------

pub fn resolve_binary(custom: &str) -> Option<PathBuf> {
    if let Ok(env_bin) = std::env::var("CODEANY_IMC_BIN") {
        let p = PathBuf::from(env_bin.trim());
        if !env_bin.trim().is_empty() && p.is_file() {
            return Some(p);
        }
    }
    if !custom.trim().is_empty() {
        let p = PathBuf::from(custom.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(BIN_NAME);
        if sibling.is_file() {
            return Some(sibling);
        }
    }
    let home_bin = crate::paths::home().join("bin").join(BIN_NAME);
    if home_bin.is_file() {
        return Some(home_bin);
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join(BIN_NAME);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[derive(Deserialize)]
struct SidecarHandshake {
    port: u16,
    token: String,
    #[serde(default)]
    version: String,
}

struct RunningSidecar {
    child: Child,
    _stdin: ChildStdin,
    port: u16,
    token: String,
    version: String,
    binary: PathBuf,
}

#[derive(Clone, Default)]
struct SidecarStatusSnapshot {
    running: bool,
    version: String,
    last_error: Option<String>,
}

static SIDECAR: LazyLock<AsyncMutex<Option<RunningSidecar>>> =
    LazyLock::new(|| AsyncMutex::new(None));
static STATUS: LazyLock<Mutex<SidecarStatusSnapshot>> =
    LazyLock::new(|| Mutex::new(SidecarStatusSnapshot::default()));
static BRIDGE_WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);

pub fn notify_bridge() {
    BRIDGE_WAKE.notify_waiters();
}

pub async fn wait_bridge_wake() {
    BRIDGE_WAKE.notified().await;
}

pub fn set_bridge_error(err: Option<String>) {
    STATUS.lock().unwrap().last_error = err;
}

pub fn public_config(cfg: &Config) -> PublicConfig {
    let resolved = resolve_binary(&cfg.binary_path);
    let snap = STATUS.lock().unwrap().clone();
    PublicConfig {
        enabled: cfg.enabled,
        binary_found: resolved.is_some(),
        binary_path: resolved
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        custom_binary_path: cfg.binary_path.clone(),
        running: snap.running,
        version: snap.version,
        last_error: snap.last_error,
    }
}

pub fn sidecar_db_path() -> PathBuf {
    crate::paths::home().join("imc.db")
}

pub fn sidecar_key_path() -> PathBuf {
    crate::paths::home().join("imc.key")
}

/// Ensure the local `imc sidecar` process is running and return a ready client.
pub async fn ensure_running() -> Result<Client> {
    let cfg = load_config();
    let binary = resolve_binary(&cfg.binary_path).ok_or_else(|| {
        anyhow!(
            "imc sidecar binary not found. Place `{BIN_NAME}` in ~/.codeany/bin/ or set CODEANY_IMC_BIN."
        )
    })?;

    let mut guard = SIDECAR.lock().await;
    if let Some(running) = guard.as_mut() {
        match running.child.try_wait() {
            Ok(None) if running.binary == binary => {
                return Ok(Client::local(running.port, running.token.clone()));
            }
            _ => {
                *guard = None;
                let mut st = STATUS.lock().unwrap();
                st.running = false;
            }
        }
    }

    let db_path = sidecar_db_path();
    let key_path = sidecar_key_path();
    let mut cmd = Command::new(&binary);
    cmd.arg("sidecar")
        .arg("--db")
        .arg(&db_path)
        .arg("--secret-file")
        .arg(&key_path)
        .arg("--addr")
        .arg("127.0.0.1:0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to launch imc sidecar at {}", binary.display()))?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("imc sidecar stdin pipe unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("imc sidecar stdout pipe unavailable"))?;
    let stderr = child.stderr.take();

    if let Some(stderr) = stderr {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                eprintln!("codeany[imc]: {line}");
            }
        });
    }

    let mut stdout_lines = BufReader::new(stdout).lines();
    let handshake_line = match tokio::time::timeout(SIDECAR_HANDSHAKE_TIMEOUT, stdout_lines.next_line()).await {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) => {
            let _ = child.kill().await;
            let msg = "imc sidecar exited before emitting handshake".to_string();
            set_bridge_error(Some(msg.clone()));
            bail!(msg);
        }
        Ok(Err(err)) => {
            let _ = child.kill().await;
            let msg = format!("failed reading imc sidecar handshake: {err}");
            set_bridge_error(Some(msg.clone()));
            bail!(msg);
        }
        Err(_) => {
            let _ = child.kill().await;
            let msg = "timed out waiting for imc sidecar handshake".to_string();
            set_bridge_error(Some(msg.clone()));
            bail!(msg);
        }
    };

    let hs: SidecarHandshake = serde_json::from_str(handshake_line.trim()).map_err(|err| {
        anyhow!("invalid imc sidecar handshake ({err}): {handshake_line}")
    })?;
    if hs.port == 0 || hs.token.is_empty() {
        let _ = child.kill().await;
        bail!("imc sidecar returned empty port or token");
    }

    // Keep draining stdout so the child never blocks on a full pipe.
    tokio::spawn(async move {
        while let Ok(Some(_)) = stdout_lines.next_line().await {}
    });

    {
        let mut st = STATUS.lock().unwrap();
        st.running = true;
        st.version = hs.version.clone();
        st.last_error = None;
    }

    let client = Client::local(hs.port, hs.token.clone());
    *guard = Some(RunningSidecar {
        child,
        _stdin: stdin,
        port: hs.port,
        token: hs.token,
        version: hs.version,
        binary,
    });
    Ok(client)
}

/// Gracefully stop the running `imc sidecar` subprocess (if any).
pub async fn stop_sidecar() {
    let mut guard = SIDECAR.lock().await;
    if let Some(mut running) = guard.take() {
        drop(running._stdin);
        let _ = tokio::time::timeout(Duration::from_secs(3), running.child.wait()).await;
        let _ = running.child.kill().await;
    }
    STATUS.lock().unwrap().running = false;
}

// ---- HTTP + SSE client ------------------------------------------------------

fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(Policy::none())
            .user_agent(concat!("CodeAny/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("imc reqwest client")
    })
}

fn stream_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(Policy::none())
            .user_agent(concat!("CodeAny/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("imc stream reqwest client")
    })
}

#[derive(Clone, Debug)]
pub struct Client {
    base_url: String,
    token: String,
}

impl Client {
    pub fn local(port: u16, token: String) -> Self {
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            token,
        }
    }

    pub fn new(base_url: String, token: String) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
        }
    }

    async fn request_json<T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        timeout: Option<Duration>,
    ) -> Result<T> {
        let url = format!("{}{}", self.base_url, path);
        let mut req = http_client()
            .request(method, &url)
            .bearer_auth(&self.token)
            .header("Accept", "application/json");
        if let Some(t) = timeout {
            req = req.timeout(t);
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("could not reach imc at {url}"))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            if let Ok(v) = serde_json::from_str::<Value>(&text)
                && let Some(msg) = v["error"]["message"].as_str()
            {
                let code = v["error"]["code"].as_str().unwrap_or("imc_error");
                bail!("{code}: {msg}");
            }
            bail!("imc HTTP {}: {}", status.as_u16(), text.trim());
        }
        serde_json::from_str(&text)
            .with_context(|| format!("invalid JSON from imc {path}: {text}"))
    }

    pub async fn list_accounts(&self) -> Result<Vec<Account>> {
        #[derive(Deserialize)]
        struct Resp {
            #[serde(default)]
            accounts: Vec<Account>,
        }
        let resp: Resp = self
            .request_json(reqwest::Method::GET, "/v1/accounts", None, None)
            .await?;
        Ok(resp.accounts)
    }

    pub async fn delete_account(&self, id: &str) -> Result<()> {
        let _: Value = self
            .request_json(
                reqwest::Method::DELETE,
                &format!("/v1/accounts/{id}"),
                None,
                None,
            )
            .await?;
        Ok(())
    }

    pub async fn start_wechat_login(&self, owner: &str) -> Result<WeChatLoginStart> {
        self.request_json(
            reqwest::Method::POST,
            "/v1/accounts/wechat/login",
            Some(&json!({ "owner": owner })),
            None,
        )
        .await
    }

    pub async fn poll_wechat_login(&self, session_id: &str) -> Result<WeChatLoginStatus> {
        self.request_json(
            reqwest::Method::GET,
            &format!("/v1/accounts/wechat/login/{session_id}"),
            None,
            Some(WECHAT_POLL_HTTP_TIMEOUT),
        )
        .await
    }

    pub async fn connect_telegram(&self, owner: &str, bot_token: &str) -> Result<TelegramConnectResult> {
        self.request_json(
            reqwest::Method::POST,
            "/v1/accounts/telegram",
            Some(&json!({ "owner": owner, "botToken": bot_token })),
            None,
        )
        .await
    }

    pub async fn create_start_link(
        &self,
        account_id: &str,
        data: &str,
        ttl_seconds: u64,
    ) -> Result<StartLink> {
        #[derive(Deserialize)]
        struct Resp {
            link: StartLink,
        }
        let resp: Resp = self
            .request_json(
                reqwest::Method::POST,
                &format!("/v1/accounts/{account_id}/links"),
                Some(&json!({ "data": data, "ttlSeconds": ttl_seconds })),
                None,
            )
            .await?;
        Ok(resp.link)
    }

    pub async fn send_message(&self, req: &SendMessageReq) -> Result<SendMessageResp> {
        let body = serde_json::to_value(req)?;
        self.request_json(reqwest::Method::POST, "/v1/messages", Some(&body), Some(Duration::from_secs(60)))
            .await
    }

    pub async fn send_typing(&self, account_id: &str, chat_id: &str) -> Result<()> {
        let _: Value = self
            .request_json(
                reqwest::Method::POST,
                "/v1/typing",
                Some(&json!({ "accountId": account_id, "chatId": chat_id })),
                Some(Duration::from_secs(10)),
            )
            .await?;
        Ok(())
    }

    pub async fn download_media(&self, media_id: &str) -> Result<(Vec<u8>, String, String)> {
        let url = format!("{}/v1/media/{media_id}", self.base_url);
        let resp = http_client()
            .get(&url)
            .bearer_auth(&self.token)
            .send()
            .await
            .with_context(|| format!("failed downloading imc media {media_id}"))?;
        if !resp.status().is_success() {
            bail!("imc media download HTTP {}", resp.status().as_u16());
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let filename = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_disposition_filename)
            .unwrap_or_default();
        let bytes = resp.bytes().await?.to_vec();
        if bytes.len() > MAX_MEDIA_BYTES {
            bail!("imc media exceeds 25 MB limit");
        }
        Ok((bytes, content_type, filename))
    }

    pub async fn ack_event(&self, event_id: &str) -> Result<()> {
        let _: Value = self
            .request_json(
                reqwest::Method::POST,
                &format!("/v1/events/{event_id}/ack"),
                None,
                Some(Duration::from_secs(10)),
            )
            .await?;
        Ok(())
    }

    pub async fn nack_event(&self, event_id: &str, delay_ms: u64, error: &str) -> Result<()> {
        let _: Value = self
            .request_json(
                reqwest::Method::POST,
                &format!("/v1/events/{event_id}/nack"),
                Some(&json!({ "delayMs": delay_ms, "error": error })),
                Some(Duration::from_secs(10)),
            )
            .await?;
        Ok(())
    }

    /// Consume `GET /v1/events/stream` SSE frames until cancelled or disconnected.
    pub async fn stream_events<F, Fut>(&self, cancel: CancellationToken, mut on_event: F) -> Result<()>
    where
        F: FnMut(ImcEvent) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let url = format!("{}/v1/events/stream", self.base_url);
        let resp = stream_http_client()
            .get(&url)
            .bearer_auth(&self.token)
            .header("Accept", "text/event-stream")
            .send()
            .await
            .with_context(|| format!("could not connect to imc SSE stream at {url}"))?;
        if !resp.status().is_success() {
            bail!("imc event stream HTTP {}", resp.status().as_u16());
        }

        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut data_lines: Vec<String> = Vec::new();

        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                next = stream.next() => match next {
                    Some(Ok(bytes)) => bytes,
                    Some(Err(err)) => return Err(anyhow!("imc event stream read error: {err}")),
                    None => return Ok(()),
                }
            };
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buf.find('\n') {
                let mut line = buf[..pos].to_string();
                buf.drain(..=pos);
                if line.ends_with('\r') {
                    line.pop();
                }
                if line.is_empty() {
                    if !data_lines.is_empty() {
                        let raw = data_lines.join("\n");
                        data_lines.clear();
                        match serde_json::from_str::<ImcEvent>(&raw) {
                            Ok(ev) => on_event(ev).await,
                            Err(err) => {
                                eprintln!("codeany[imc]: ignoring malformed SSE payload: {err}");
                            }
                        }
                    }
                    continue;
                }
                if line.starts_with(':') {
                    continue;
                }
                if let Some(rest) = line.strip_prefix("data:") {
                    data_lines.push(rest.trim_start().to_string());
                }
            }
        }
    }
}

pub fn encode_outbound_file(path: &Path) -> Option<OutboundMedia> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() || bytes.len() > MAX_MEDIA_BYTES {
        return None;
    }
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("attachment")
        .to_string();
    let content_type = guess_content_type(path).to_string();
    Some(OutboundMedia {
        media_id: None,
        data: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        filename: Some(filename),
        content_type: Some(content_type),
    })
}

fn guess_content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("pdf") => "application/pdf",
        Some("mp4") => "video/mp4",
        Some("mp3") => "audio/mpeg",
        Some("txt" | "md") => "text/plain",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

fn parse_content_disposition_filename(header: &str) -> Option<String> {
    for part in header.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("filename*=UTF-8''") {
            return Some(urlencoding_decode(rest));
        }
        if let Some(rest) = part.strip_prefix("filename=") {
            return Some(rest.trim_matches('"').to_string());
        }
    }
    None
}

fn urlencoding_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---- Desktop & Sync RPC entrypoints ----------------------------------------

pub async fn serve_desktop(method: &str, mut params: Value) -> Result<Value> {
    let device = params
        .as_object_mut()
        .and_then(|map| map.remove("device"))
        .and_then(|v| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    if let Some(machine) = device {
        let remote_method = match method {
            "imc.overview" => "imc.admin_overview",
            "imc.set_enabled" => "imc.admin_set_enabled",
            "imc.save_config" => "imc.admin_save_config",
            "imc.wechat_login_start" => "imc.admin_wechat_login_start",
            "imc.wechat_login_poll" => "imc.admin_wechat_login_poll",
            "imc.telegram_connect" => "imc.admin_telegram_connect",
            "imc.create_link" => "imc.admin_create_link",
            "imc.save_binding" => "imc.admin_save_binding",
            "imc.disconnect_account" => "imc.admin_disconnect_account",
            _ => bail!("unknown desktop imc method '{method}'"),
        };
        return crate::agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE)
            .call(remote_method, params)
            .await;
    }

    serve_admin_local(method, params).await
}

pub async fn serve_sync(method: &str, params: Value) -> Result<Value> {
    if method.starts_with("imc.admin_") {
        return serve_admin_local(method, params).await;
    }
    bail!("unknown imc sync method '{method}'")
}

async fn build_overview() -> Overview {
    let cfg = load_config();
    let mut accounts = Vec::new();
    // Only spin up sidecar on overview if enabled or already has bindings/accounts DB.
    let should_query = cfg.enabled || !cfg.bindings.is_empty() || sidecar_db_path().is_file();
    if should_query && resolve_binary(&cfg.binary_path).is_some() {
        match ensure_running().await {
            Ok(client) => match client.list_accounts().await {
                Ok(list) => accounts = list,
                Err(err) => set_bridge_error(Some(format!("{err:#}"))),
            },
            Err(err) => set_bridge_error(Some(format!("{err:#}"))),
        }
    }
    Overview {
        config: public_config(&cfg),
        accounts,
        bindings: cfg.bindings,
    }
}

async fn serve_admin_local(method: &str, params: Value) -> Result<Value> {
    match method {
        "imc.overview" | "imc.admin_overview" => Ok(serde_json::to_value(build_overview().await)?),
        "imc.set_enabled" | "imc.admin_set_enabled" => {
            let enabled = params["enabled"]
                .as_bool()
                .ok_or_else(|| anyhow!("enabled is required"))?;
            let pub_cfg = set_enabled(enabled)?;
            if !enabled {
                stop_sidecar().await;
            }
            Ok(serde_json::to_value(pub_cfg)?)
        }
        "imc.save_config" | "imc.admin_save_config" => {
            let binary_path = params["binary_path"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let pub_cfg = save_binary_path(binary_path)?;
            Ok(serde_json::to_value(pub_cfg)?)
        }
        "imc.wechat_login_start" | "imc.admin_wechat_login_start" => {
            let client = ensure_running().await?;
            let started = client.start_wechat_login("local").await?;
            Ok(serde_json::to_value(started)?)
        }
        "imc.wechat_login_poll" | "imc.admin_wechat_login_poll" => {
            let session_id = params["sessionId"]
                .as_str()
                .or_else(|| params["session_id"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("sessionId is required"))?;
            let client = ensure_running().await?;
            let st = client.poll_wechat_login(session_id).await?;
            if st.status == "confirmed"
                && let Some(ref acc) = st.account
            {
                let target_id = params["target_id"].as_str().unwrap_or("").trim().to_string();
                let target_kind = params["target_kind"]
                    .as_str()
                    .unwrap_or("bot")
                    .trim()
                    .to_string();
                let label = if acc.external_id.is_empty() {
                    "WeChat Bot".to_string()
                } else {
                    acc.external_id.clone()
                };
                let _ = upsert_binding(SaveBindingInput {
                    account_id: acc.id.clone(),
                    channel: "wechat".into(),
                    label,
                    target_id,
                    target_kind,
                    owner_only: true,
                    enabled: true,
                });
            }
            Ok(serde_json::to_value(st)?)
        }
        "imc.telegram_connect" | "imc.admin_telegram_connect" => {
            let bot_token = params["botToken"]
                .as_str()
                .or_else(|| params["bot_token"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("botToken is required"))?;
            let target_id = params["target_id"].as_str().unwrap_or("").trim().to_string();
            let target_kind = params["target_kind"]
                .as_str()
                .unwrap_or("bot")
                .trim()
                .to_string();
            let client = ensure_running().await?;
            let res = client.connect_telegram("local", bot_token).await?;
            let label = if !res.bot.username.is_empty() {
                format!("@{}", res.bot.username)
            } else if !res.bot.name.is_empty() {
                res.bot.name.clone()
            } else {
                res.account.external_id.clone()
            };
            let _ = upsert_binding(SaveBindingInput {
                account_id: res.account.id.clone(),
                channel: "telegram".into(),
                label,
                target_id,
                target_kind,
                owner_only: true,
                enabled: true,
            })?;
            let link = client
                .create_start_link(&res.account.id, "pair:owner", 24 * 3600)
                .await
                .ok();
            let overview = build_overview().await;
            Ok(json!({
                "account": res.account,
                "bot": res.bot,
                "link": link,
                "overview": overview,
            }))
        }
        "imc.create_link" | "imc.admin_create_link" => {
            let account_id = params["account_id"]
                .as_str()
                .or_else(|| params["accountId"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("account_id is required"))?;
            let client = ensure_running().await?;
            let link = client
                .create_start_link(account_id, "pair:owner", 24 * 3600)
                .await?;
            Ok(serde_json::to_value(link)?)
        }
        "imc.save_binding" | "imc.admin_save_binding" => {
            let input: SaveBindingInput = serde_json::from_value(params)?;
            let _ = upsert_binding(input)?;
            Ok(serde_json::to_value(build_overview().await)?)
        }
        "imc.disconnect_account" | "imc.admin_disconnect_account" => {
            let account_id = params["account_id"]
                .as_str()
                .or_else(|| params["accountId"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("account_id is required"))?;
            if let Ok(client) = ensure_running().await {
                let _ = client.delete_account(account_id).await;
            }
            let _ = remove_binding(account_id)?;
            Ok(serde_json::to_value(build_overview().await)?)
        }
        _ => bail!("unknown desktop imc method '{method}'"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_content_disposition_filenames() {
        assert_eq!(
            parse_content_disposition_filename("attachment; filename*=UTF-8''hello%20world.png"),
            Some("hello world.png".to_string())
        );
        assert_eq!(
            parse_content_disposition_filename(r#"attachment; filename="report.pdf""#),
            Some("report.pdf".to_string())
        );
    }

    #[test]
    fn guesses_common_mime_types() {
        assert_eq!(guess_content_type(Path::new("a.PNG")), "image/png");
        assert_eq!(guess_content_type(Path::new("doc.pdf")), "application/pdf");
        assert_eq!(guess_content_type(Path::new("bin.xyz")), "application/octet-stream");
    }

    #[tokio::test]
    async fn streams_sse_events_and_acks() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // 1. GET /v1/events/stream
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("GET /v1/events/stream "));
            assert!(req.to_ascii_lowercase().contains("authorization: bearer imc_local_test"));
            let payload = r#"{"id":"evt_1","type":"message.received","createdAt":"2026-12-07T00:00:00Z","account":{"id":"acc_1","channel":"telegram","externalId":"123","owner":"local"},"message":{"id":"99","chatId":"555","chatType":"dm","sender":{"id":"555","name":"Alice","username":"alice"},"text":"hi bot"}}"#;
            let sse = format!(": ready\n\nid: evt_1\nevent: message.received\ndata: {payload}\n\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                sse.len(),
                sse
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            drop(sock);

            // 2. POST /v1/events/evt_1/ack
            let (mut sock, _) = listener.accept().await.unwrap();
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("POST /v1/events/evt_1/ack "));
            let body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = Client::local(addr.port(), "imc_local_test".into());
        let cancel = CancellationToken::new();
        let mut received = Vec::new();
        let ack_client = client.clone();
        client
            .stream_events(cancel, |ev| {
                let id = ev.id.clone();
                received.push(ev);
                let cl = ack_client.clone();
                async move {
                    cl.ack_event(&id).await.unwrap();
                }
            })
            .await
            .unwrap();

        assert_eq!(received.len(), 1);
        assert_eq!(received[0].id, "evt_1");
        assert_eq!(received[0].account.channel, "telegram");
        assert_eq!(received[0].message.as_ref().unwrap().text, "hi bot");
        server.await.unwrap();
    }
}
