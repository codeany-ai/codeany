//! Connany integration: store the Connany provider configuration and API key
//! in CodeAny's unified `integrations` SQLite table (`provider = "connany"`),
//! while delegating OAuth authorization, token storage, and upstream tool
//! execution to that Connany instance.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{LazyLock, Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow, bail};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

pub const PROVIDER: &str = "connany";
const HTTP_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_WAIT_SECS: u64 = 45;
const MAX_WAIT_SECS: u64 = 60;
const MAX_SESSION_CACHE: usize = 256;

/// How Connany is connected on this device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Use codeany.ai's cloud Connany proxy when signed in.
    #[default]
    Cloud,
    /// Use a custom Connany server URL + project API key.
    Custom,
}

/// Persisted in CodeAny's `integrations` SQLite table under `provider = "connany"`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Config {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub user_id: String,
    /// True once a row has been explicitly saved in SQLite.
    #[serde(skip)]
    pub persisted: bool,
}

impl Config {
    pub fn has_custom(&self) -> bool {
        !self.base_url.trim().is_empty() && !self.api_key.trim().is_empty()
    }

    /// Which backend is active given current `codeany.ai` sign-in state.
    pub fn active_mode(&self, cloud: Option<&crate::remote::CloudAuth>) -> Option<Mode> {
        match self.mode {
            Mode::Custom if self.has_custom() => Some(Mode::Custom),
            Mode::Cloud if cloud.is_some() => Some(Mode::Cloud),
            _ if self.has_custom() => Some(Mode::Custom),
            _ if cloud.is_some() => Some(Mode::Cloud),
            _ => None,
        }
    }

    pub fn effective_enabled(&self, cloud: Option<&crate::remote::CloudAuth>) -> bool {
        match self.active_mode(cloud) {
            None => false,
            Some(Mode::Custom) => self.enabled,
            // Signed-in users get codeany.ai cloud Connectors enabled by default
            // unless they explicitly toggled the switch off.
            Some(Mode::Cloud) => {
                if self.persisted {
                    self.enabled
                } else {
                    true
                }
            }
        }
    }

    pub fn to_public(&self) -> PublicConfig {
        let cloud = crate::remote::cloud_auth();
        let active = self.active_mode(cloud.as_ref());
        let mode = match active {
            Some(Mode::Cloud) => "cloud",
            Some(Mode::Custom) => "custom",
            None => "none",
        }
        .to_string();
        PublicConfig {
            configured: active.is_some(),
            enabled: self.effective_enabled(cloud.as_ref()),
            mode,
            signed_in: cloud.is_some(),
            account: cloud.as_ref().and_then(|c| c.account_email.clone()),
            cloud_url: cloud_connany_origin(cloud.as_ref()),
            custom_configured: self.has_custom(),
            base_url: self.base_url.clone(),
            has_api_key: !self.api_key.is_empty(),
            api_key_hint: mask_api_key(&self.api_key),
            user_id: self.user_id.clone(),
        }
    }
}

/// Safe view of the Connany configuration returned to the desktop UI.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicConfig {
    pub configured: bool,
    pub enabled: bool,
    /// `"cloud"`, `"custom"`, or `"none"`.
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub signed_in: bool,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub cloud_url: String,
    #[serde(default)]
    pub custom_configured: bool,
    pub base_url: String,
    pub has_api_key: bool,
    pub api_key_hint: String,
    pub user_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SaveInput {
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CategoryInfo {
    pub name: String,
    pub title: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectorInfo {
    pub name: String,
    pub title: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub avatar_url: String,
    #[serde(default)]
    pub tools_synced_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectionInfo {
    pub id: String,
    pub external_user_id: String,
    pub connector: String,
    pub status: String,
    #[serde(default)]
    pub identity: Value,
    #[serde(default)]
    pub needs_access: bool,
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub revocation_status: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl ConnectionInfo {
    pub fn account_name(&self) -> Option<&str> {
        self.identity["account_name"].as_str().filter(|s| !s.is_empty())
    }

    pub fn workspace_name(&self) -> Option<&str> {
        self.identity["workspace_name"].as_str().filter(|s| !s.is_empty())
    }

    pub fn display_label(&self) -> String {
        match (self.account_name(), self.workspace_name()) {
            (Some(acc), Some(ws)) if acc != ws => format!("{acc} ({ws})"),
            (Some(acc), _) => acc.to_string(),
            (None, Some(ws)) => ws.to_string(),
            (None, None) => self.id.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectSessionInfo {
    pub id: String,
    pub connector: String,
    pub status: String,
    #[serde(default)]
    pub expires_at: String,
    #[serde(default)]
    pub connect_url: Option<String>,
    #[serde(default)]
    pub connection_id: Option<String>,
    #[serde(default)]
    pub error_code: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccessResponse {
    #[serde(default)]
    pub add_url: Option<String>,
    #[serde(default)]
    pub total: usize,
    #[serde(default)]
    pub next_page: Option<usize>,
    #[serde(default)]
    pub data: Vec<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolInfo {
    pub name: String,
    pub connector: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub required_permissions: Vec<String>,
    #[serde(default)]
    pub input_schema: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Overview {
    pub config: PublicConfig,
    /// True only when the Connany server actually answered and connectors are ready.
    #[serde(default)]
    pub connected: bool,
    pub categories: Vec<CategoryInfo>,
    pub connectors: Vec<ConnectorInfo>,
    pub connections: Vec<ConnectionInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestResult {
    pub connector_count: usize,
}

#[derive(Debug)]
pub struct ApiError {
    #[allow(dead_code)]
    pub status: u16,
    pub code: String,
    pub message: String,
    pub details: Option<Value>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)?;
        if let Some(details) = &self.details {
            if let Some(upstream) = details["upstream_message"].as_str().filter(|s| !s.is_empty()) {
                write!(f, "\nUpstream said: {upstream}")?;
            }
            if let Some(content) = details["result"]["content"].as_array() {
                let text: Vec<&str> = content
                    .iter()
                    .filter(|c| c["type"].as_str() == Some("text"))
                    .filter_map(|c| c["text"].as_str())
                    .collect();
                if !text.is_empty() {
                    write!(f, "\n{}", text.join("\n"))?;
                }
            }
        }
        if let Some(hint) = error_hint(&self.code) {
            write!(f, "\n{hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

fn error_hint(code: &str) -> Option<&'static str> {
    match code {
        "reauth_required" => Some(
            "The connection needs to be authorized again: call connect with this connection_id and show the link to the user.",
        ),
        "connection_revoked" => Some(
            "The connection was disconnected: call connect to authorize the account again.",
        ),
        "connector_not_configured" => Some(
            "This connector is not enabled on the configured Connany server. Call list_connectors to see enabled ones.",
        ),
        "unauthorized" => Some(
            "Connany rejected the API key. Check the Connany API key in Settings -> Integrations.",
        ),
        "rate_limited" => Some("Too many requests to Connany: wait a minute and retry."),
        _ => None,
    }
}

static SESSION_CONNECTORS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Cached `(title, avatar_url)` per connector slug populated by `Client::connectors`.
static CONNECTOR_META: LazyLock<Mutex<HashMap<String, (String, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn remember_connector_meta(connectors: &[ConnectorInfo]) {
    let mut map = CONNECTOR_META.lock().unwrap();
    for c in connectors {
        map.insert(c.name.clone(), (c.title.clone(), c.avatar_url.clone()));
    }
}

pub fn pretty_connector_title(connector: &str) -> String {
    if let Some((title, _)) = CONNECTOR_META.lock().unwrap().get(connector)
        && !title.is_empty()
    {
        return title.clone();
    }
    match connector {
        "github" => "GitHub".into(),
        "gitlab" => "GitLab".into(),
        "posthog" => "PostHog".into(),
        "clickup" => "ClickUp".into(),
        "paypal" => "PayPal".into(),
        "monday" => "monday.com".into(),
        "microsoft_365" => "Microsoft 365".into(),
        "gmail" => "Gmail".into(),
        "outlook" => "Outlook".into(),
        "zoho_mail" => "Zoho Mail".into(),
        "google_calendar" => "Google Calendar".into(),
        "google_drive" => "Google Drive".into(),
        "google_sheets" => "Google Sheets".into(),
        "google_docs" => "Google Docs".into(),
        "google_analytics" => "Google Analytics".into(),
        "google_search_console" => "Google Search Console".into(),
        other => other
            .split(['_', '-'])
            .filter(|part| !part.is_empty())
            .map(|part| {
                let mut chars = part.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn icon_cache_dir() -> PathBuf {
    crate::paths::home().join("connector-icons")
}

fn safe_connector_slug(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn icon_cache_path(name: &str) -> Option<PathBuf> {
    safe_connector_slug(name).then(|| icon_cache_dir().join(format!("{name}.svg")))
}

/// Download and cache any missing connector SVG icons from their `avatar_url`.
/// Returns how many new icons were written to disk.
pub async fn fetch_missing_icons(items: Vec<(String, String)>) -> usize {
    let mut fetched = 0usize;
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent(concat!("CodeAny/", env!("CARGO_PKG_VERSION")))
        .build()
    {
        Ok(c) => c,
        Err(_) => return 0,
    };
    for (name, url) in items {
        let Some(dest) = icon_cache_path(&name) else { continue };
        if dest.exists() {
            continue;
        }
        if !(url.starts_with("https://") || url.starts_with("http://localhost") || url.starts_with("http://127.0.0.1")) {
            continue;
        }
        let Ok(resp) = client.get(&url).send().await else { continue };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(text) = resp.text().await else { continue };
        let trimmed = text.trim();
        if !trimmed.starts_with("<svg") && !trimmed.contains("<svg") {
            continue;
        }
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = dest.with_extension("svg.tmp");
        if std::fs::write(&tmp, trimmed.as_bytes()).is_ok() && std::fs::rename(&tmp, &dest).is_ok() {
            fetched += 1;
        }
    }
    fetched
}

#[cfg(feature = "app")]
pub fn icon_image(name: &str, dark: bool) -> Option<std::sync::Arc<gpui_kit::Image>> {
    use std::sync::Arc;
    static IMAGES: LazyLock<Mutex<HashMap<(String, bool), Arc<gpui_kit::Image>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let key = (name.to_string(), dark);
    if let Some(img) = IMAGES.lock().unwrap().get(&key) {
        return Some(img.clone());
    }
    let path = icon_cache_path(name)?;
    let svg = std::fs::read_to_string(path).ok()?;
    let ink = if dark { "#f4f4f5" } else { "#18181b" };
    let themed = if svg.contains("currentColor") {
        svg.replace("currentColor", ink)
    } else {
        svg
    };
    let image = Arc::new(gpui_kit::Image::from_bytes(
        gpui_kit::ImageFormat::Svg,
        themed.into_bytes(),
    ));
    IMAGES.lock().unwrap().insert(key, image.clone());
    Some(image)
}

fn remember_session(session_id: &str, connector: &str) {
    let mut map = SESSION_CONNECTORS.lock().unwrap();
    if map.len() >= MAX_SESSION_CACHE {
        map.clear();
    }
    map.insert(session_id.to_string(), connector.to_string());
}

fn lookup_session_connector(session_id: &str) -> Option<String> {
    SESSION_CONNECTORS.lock().unwrap().get(session_id).cloned()
}

fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(Policy::none())
            .user_agent(concat!("CodeAny/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("reqwest client")
    })
}

fn legacy_config_path() -> PathBuf {
    crate::paths::home().join("connany.json")
}

/// Whether `base_url` points to loopback (`localhost` / `127.0.0.1` / `::1`)
/// and therefore cannot be reached from another device.
pub fn is_local_only_url(base_url: &str) -> bool {
    Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| matches!(h, "localhost" | "127.0.0.1" | "[::1]" | "::1")))
        .unwrap_or(false)
}

/// Mask an API key for display (e.g. `cn_live_…abcd`).
pub fn mask_api_key(key: &str) -> String {
    let key = key.trim();
    if key.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "••••••••".to_string();
    }
    let prefix_len = if key.starts_with("cn_live_") || key.starts_with("cn_test_") { 8 } else { 4 };
    let prefix: String = chars.iter().take(prefix_len).collect();
    let suffix: String = chars.iter().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{prefix}…{suffix}")
}

/// Validate and normalize a Connany server origin URL.
/// Matches Connany's SDK rules: HTTPS origin, or HTTP on localhost / 127.0.0.1 / ::1.
pub fn normalize_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        bail!("Connany URL is required.");
    }
    let parsed = Url::parse(trimmed).context("Invalid Connany URL.")?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "/" && !parsed.path().is_empty())
    {
        bail!("Connany URL must be an origin without path, query, or credentials (e.g. https://connany.example.com).");
    }
    let host = parsed.host_str().unwrap_or("");
    let is_local = matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1");
    match parsed.scheme() {
        "https" => {}
        "http" if is_local => {}
        _ => bail!("Connany URL must use HTTPS (HTTP is only allowed for localhost / 127.0.0.1)."),
    }
    Ok(parsed.origin().ascii_serialization())
}

fn cloud_connany_origin(cloud: Option<&crate::remote::CloudAuth>) -> String {
    if let Ok(override_url) = std::env::var("CODEANY_CLOUD_CONNANY_URL")
        && !override_url.trim().is_empty()
    {
        return override_url.trim().trim_end_matches('/').to_string();
    }
    cloud
        .map(|c| c.site_url.clone())
        .unwrap_or_else(|| "https://codeany.ai".into())
}

fn config_from_record(rec: crate::db::IntegrationRecord) -> Config {
    let base_url = rec.config["base_url"].as_str().unwrap_or("").to_string();
    let user_id = rec.config["user_id"].as_str().unwrap_or("").to_string();
    let api_key = rec.secrets["api_key"].as_str().unwrap_or("").to_string();
    let mode = match rec.config["mode"].as_str() {
        Some("cloud") => Mode::Cloud,
        Some("custom") => Mode::Custom,
        _ if !base_url.trim().is_empty() && !api_key.trim().is_empty() => Mode::Custom,
        _ => Mode::Cloud,
    };
    Config {
        enabled: rec.enabled,
        mode,
        base_url,
        user_id,
        api_key,
        persisted: true,
    }
}

fn persist_config(cfg: &Config) -> Result<()> {
    let db = crate::db::Db::open(&crate::paths::database())
        .context("could not open CodeAny database")?;
    let mode_str = match cfg.mode {
        Mode::Cloud => "cloud",
        Mode::Custom => "custom",
    };
    let config = json!({
        "mode": mode_str,
        "base_url": cfg.base_url,
        "user_id": cfg.user_id,
    });
    let secrets = json!({
        "api_key": cfg.api_key,
    });
    db.save_integration(PROVIDER, cfg.enabled, &config, &secrets)
        .context("could not save Connany integration")?;
    Ok(())
}

pub fn load_config() -> Config {
    if let Ok(db) = crate::db::Db::open(&crate::paths::database()) {
        if let Some(rec) = db.load_integration(PROVIDER) {
            return config_from_record(rec);
        }
        // One-time migration from legacy `connany.json` if present.
        let legacy = legacy_config_path();
        if let Ok(text) = std::fs::read_to_string(&legacy)
            && let Ok(mut cfg) = serde_json::from_str::<Config>(&text)
            && cfg.has_custom()
        {
            cfg.mode = Mode::Custom;
            cfg.persisted = true;
            if persist_config(&cfg).is_ok() {
                let _ = std::fs::remove_file(&legacy);
            }
            return cfg;
        }
    }
    Config::default()
}

pub fn is_enabled() -> bool {
    let cfg = load_config();
    let cloud = crate::remote::cloud_auth();
    cfg.effective_enabled(cloud.as_ref())
}

pub fn save_config(input: SaveInput) -> Result<PublicConfig> {
    let existing = load_config();
    let base_url = normalize_base_url(&input.base_url)?;
    let api_key = if !input.api_key.trim().is_empty() {
        input.api_key.trim().to_string()
    } else if !existing.api_key.trim().is_empty() {
        existing.api_key.clone()
    } else {
        bail!("Connany API key is required.");
    };
    let user_id = if !input.user_id.trim().is_empty() {
        input.user_id.trim().to_string()
    } else if !existing.user_id.trim().is_empty() {
        existing.user_id.clone()
    } else {
        format!("codeany_{}", uuid::Uuid::new_v4().simple())
    };
    let enabled = input.enabled.unwrap_or(true);
    let cfg = Config {
        enabled,
        mode: Mode::Custom,
        base_url,
        api_key,
        user_id,
        persisted: true,
    };
    persist_config(&cfg)?;
    Ok(cfg.to_public())
}

pub fn use_cloud_mode() -> Result<PublicConfig> {
    let cloud = crate::remote::cloud_auth();
    if cloud.is_none() {
        bail!("Sign in with codeany.ai first.");
    }
    let mut cfg = load_config();
    cfg.mode = Mode::Cloud;
    cfg.enabled = true;
    cfg.persisted = true;
    persist_config(&cfg)?;
    Ok(cfg.to_public())
}

pub fn set_enabled(enabled: bool) -> Result<PublicConfig> {
    let mut cfg = load_config();
    let cloud = crate::remote::cloud_auth();
    let Some(active) = cfg.active_mode(cloud.as_ref()) else {
        bail!("Sign in with codeany.ai or configure Connany first.");
    };
    cfg.mode = active;
    cfg.enabled = enabled;
    cfg.persisted = true;
    persist_config(&cfg)?;
    Ok(cfg.to_public())
}

pub fn remove_config() -> Result<()> {
    let db = crate::db::Db::open(&crate::paths::database())
        .context("could not open CodeAny database")?;
    db.delete_integration(PROVIDER)
        .context("could not remove Connany integration")?;
    let legacy = legacy_config_path();
    if legacy.exists() {
        let _ = std::fs::remove_file(&legacy);
    }
    SESSION_CONNECTORS.lock().unwrap().clear();
    Ok(())
}

fn active_client() -> Result<Client> {
    let cfg = load_config();
    let cloud = crate::remote::cloud_auth();
    let Some(mode) = cfg.active_mode(cloud.as_ref()) else {
        bail!("Connany is not connected. Sign in with codeany.ai or configure Connany in Settings -> Integrations.");
    };
    if !cfg.effective_enabled(cloud.as_ref()) {
        bail!("Connectors are disabled. Enable Connany in Settings -> Integrations.");
    }
    client_for_mode(&cfg, cloud.as_ref(), mode)
}

fn configured_client() -> Result<Client> {
    let cfg = load_config();
    let cloud = crate::remote::cloud_auth();
    let Some(mode) = cfg.active_mode(cloud.as_ref()) else {
        bail!("Connany is not connected.");
    };
    client_for_mode(&cfg, cloud.as_ref(), mode)
}

fn client_for_mode(cfg: &Config, cloud: Option<&crate::remote::CloudAuth>, mode: Mode) -> Result<Client> {
    match mode {
        Mode::Custom => Client::new(cfg.base_url.clone(), cfg.api_key.clone(), cfg.user_id.clone()),
        Mode::Cloud => {
            let auth = cloud.ok_or_else(|| anyhow!("Sign in with codeany.ai to use cloud Connectors."))?;
            Client::cloud(auth)
        }
    }
}

/// REST client for one Connany server (either direct custom Connany or codeany.ai cloud proxy).
#[derive(Clone, Debug)]
pub struct Client {
    base_url: String,
    path_prefix: Vec<String>,
    api_key: String,
    extra_headers: Vec<(String, String)>,
    user_id: String,
}

impl Client {
    pub fn new(base_url: String, api_key: String, user_id: String) -> Result<Self> {
        let base_url = normalize_base_url(&base_url)?;
        if api_key.trim().is_empty() {
            bail!("Connany API key is required.");
        }
        let user_id = if user_id.trim().is_empty() {
            "codeany_default".to_string()
        } else {
            user_id.trim().to_string()
        };
        Ok(Self {
            base_url,
            path_prefix: Vec::new(),
            api_key: api_key.trim().to_string(),
            extra_headers: Vec::new(),
            user_id,
        })
    }

    pub fn cloud(auth: &crate::remote::CloudAuth) -> Result<Self> {
        let origin = normalize_base_url(&cloud_connany_origin(Some(auth)))?;
        let mut extra_headers = vec![
            ("X-CodeAny-Device-Id".into(), auth.device_id.clone()),
            ("X-CodeAny-Account-Id".into(), auth.account_id.clone()),
        ];
        if let Some(email) = auth.account_email.as_deref().filter(|s| !s.is_empty()) {
            extra_headers.push(("X-CodeAny-Account-Email".into(), email.to_string()));
        }
        Ok(Self {
            base_url: origin,
            path_prefix: vec!["api".into(), "connectors".into()],
            api_key: auth.device_token.clone(),
            extra_headers,
            user_id: auth.account_id.clone(),
        })
    }

    fn build_url(&self, segments: &[&str], query: &[(&str, &str)]) -> Result<Url> {
        let mut url = Url::parse(&self.base_url)?;
        {
            let mut segs = url.path_segments_mut().map_err(|()| anyhow!("invalid base URL"))?;
            segs.clear();
            for p in &self.path_prefix {
                segs.push(p);
            }
            for s in segments {
                segs.push(s);
            }
        }
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
        }
        Ok(url)
    }

    async fn request<T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        segments: &[&str],
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<T> {
        let url = self.build_url(segments, query)?;
        let mut req = http_client()
            .request(method, url)
            .bearer_auth(&self.api_key)
            .header("Accept", "application/json");
        for (k, v) in &self.extra_headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(body) = body {
            req = req.json(body);
        }
        let resp = req
            .send()
            .await
            .map_err(|err| anyhow!("Could not reach Connany ({}): {err}", self.base_url))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let value: Value = serde_json::from_str(&text).map_err(|_| {
            anyhow!(ApiError {
                status: status.as_u16(),
                code: "invalid_response".into(),
                message: format!("Connany returned HTTP {} with non-JSON response.", status.as_u16()),
                details: None,
            })
        })?;
        if !status.is_success() {
            let code = value["error"]["code"].as_str().unwrap_or("request_failed").to_string();
            let message = value["error"]["message"]
                .as_str()
                .unwrap_or("Connany request failed.")
                .to_string();
            let details = value["error"].get("details").cloned().filter(|v| !v.is_null());
            return Err(anyhow!(ApiError { status: status.as_u16(), code, message, details }));
        }
        serde_json::from_value(value).context("Unexpected response format from Connany.")
    }

    pub async fn connectors(&self, lang: Option<&str>) -> Result<(Vec<CategoryInfo>, Vec<ConnectorInfo>)> {
        #[derive(Deserialize)]
        struct Resp {
            #[serde(default)]
            categories: Vec<CategoryInfo>,
            #[serde(default)]
            data: Vec<ConnectorInfo>,
        }
        let query: Vec<(&str, &str)> = lang.map(|l| vec![("lang", l)]).unwrap_or_default();
        let resp: Resp = self.request(reqwest::Method::GET, &["v1", "connectors"], &query, None).await?;
        remember_connector_meta(&resp.data);
        Ok((resp.categories, resp.data))
    }

    pub async fn list_connections(
        &self,
        connector: Option<&str>,
        status: Option<&str>,
    ) -> Result<Vec<ConnectionInfo>> {
        #[derive(Deserialize)]
        struct Resp {
            #[serde(default)]
            data: Vec<ConnectionInfo>,
            #[serde(default)]
            next_cursor: Option<String>,
        }
        let mut all = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..10 {
            let mut query = vec![("external_user_id", self.user_id.as_str())];
            if let Some(c) = connector {
                query.push(("connector", c));
            }
            if let Some(s) = status {
                query.push(("status", s));
            }
            if let Some(ref cursor) = after {
                query.push(("after", cursor.as_str()));
            }
            let resp: Resp = self.request(reqwest::Method::GET, &["v1", "connections"], &query, None).await?;
            all.extend(resp.data);
            match resp.next_cursor {
                Some(next) if !next.is_empty() => after = Some(next),
                _ => break,
            }
        }
        Ok(all)
    }

    pub async fn get_connection(&self, id: &str) -> Result<ConnectionInfo> {
        self.request(
            reqwest::Method::GET,
            &["v1", "connections", id],
            &[("external_user_id", self.user_id.as_str())],
            None,
        )
        .await
    }

    pub async fn create_session(&self, connector: &str, return_url: Option<&str>) -> Result<ConnectSessionInfo> {
        let mut body = json!({ "external_user_id": self.user_id });
        if let Some(url) = return_url.filter(|u| !u.is_empty()) {
            body["return_url"] = json!(url);
        }
        self.request(reqwest::Method::POST, &["v1", "connectors", connector, "sessions"], &[], Some(&body))
            .await
    }

    pub async fn reconnect(&self, connection_id: &str, return_url: Option<&str>) -> Result<ConnectSessionInfo> {
        let mut body = json!({ "external_user_id": self.user_id });
        if let Some(url) = return_url.filter(|u| !u.is_empty()) {
            body["return_url"] = json!(url);
        }
        self.request(reqwest::Method::POST, &["v1", "connections", connection_id, "reconnect"], &[], Some(&body))
            .await
    }

    pub async fn get_session(&self, connector: &str, session_id: &str) -> Result<ConnectSessionInfo> {
        self.request(
            reqwest::Method::GET,
            &["v1", "connectors", connector, "sessions", session_id],
            &[("external_user_id", self.user_id.as_str())],
            None,
        )
        .await
    }

    pub async fn check_connection(&self, connection_id: &str) -> Result<Value> {
        let body = json!({ "external_user_id": self.user_id });
        self.request(reqwest::Method::POST, &["v1", "connections", connection_id, "check"], &[], Some(&body))
            .await
    }

    pub async fn list_access(&self, connection_id: &str) -> Result<AccessResponse> {
        self.request(
            reqwest::Method::GET,
            &["v1", "connections", connection_id, "access"],
            &[("external_user_id", self.user_id.as_str()), ("page", "1"), ("limit", "20")],
            None,
        )
        .await
    }

    pub async fn disconnect(&self, connection_id: &str) -> Result<ConnectionInfo> {
        self.request(
            reqwest::Method::DELETE,
            &["v1", "connections", connection_id],
            &[("external_user_id", self.user_id.as_str())],
            None,
        )
        .await
    }

    pub async fn list_tools(
        &self,
        connection_id: &str,
        query_text: Option<&str>,
        read_only: Option<bool>,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<(Vec<ToolInfo>, usize, Option<usize>)> {
        #[derive(Deserialize)]
        struct Resp {
            #[serde(default)]
            data: Vec<ToolInfo>,
            #[serde(default)]
            total: usize,
            #[serde(default)]
            next_offset: Option<usize>,
        }
        let limit_str = limit.map(|v| v.to_string());
        let offset_str = offset.map(|v| v.to_string());
        let ro_str = read_only.map(|v| v.to_string());
        let mut query = vec![("external_user_id", self.user_id.as_str())];
        if let Some(q) = query_text.filter(|q| !q.trim().is_empty()) {
            query.push(("query", q.trim()));
        }
        if let Some(ref ro) = ro_str {
            query.push(("read_only", ro.as_str()));
        }
        if let Some(ref l) = limit_str {
            query.push(("limit", l.as_str()));
        }
        if let Some(ref o) = offset_str {
            query.push(("offset", o.as_str()));
        }
        let resp: Resp = self
            .request(reqwest::Method::GET, &["v1", "connections", connection_id, "tools"], &query, None)
            .await?;
        Ok((resp.data, resp.total, resp.next_offset))
    }

    pub async fn call_tool(&self, connection_id: &str, tool: &str, input: Value) -> Result<Value> {
        #[derive(Deserialize)]
        struct Resp {
            data: Value,
        }
        let body = json!({ "external_user_id": self.user_id, "input": input });
        let resp: Resp = self
            .request(
                reqwest::Method::POST,
                &["v1", "connections", connection_id, "tools", tool, "call"],
                &[],
                Some(&body),
            )
            .await?;
        Ok(resp.data)
    }
}

fn connany_lang() -> &'static str {
    match crate::i18n::current() {
        crate::i18n::Language::ZhCn => "zh-CN",
        crate::i18n::Language::ZhTw => "zh-HK",
        _ => "en",
    }
}

pub async fn test_connection(base_url: &str, api_key: &str) -> Result<TestResult> {
    let key = if !api_key.trim().is_empty() {
        api_key.trim().to_string()
    } else {
        let existing = load_config();
        if existing.api_key.trim().is_empty() {
            bail!("Connany API key is required.");
        }
        existing.api_key
    };
    let client = Client::new(base_url.to_string(), key, "codeany_probe".into())?;
    let (_, connectors) = client.connectors(Some(connany_lang())).await?;
    Ok(TestResult { connector_count: connectors.len() })
}

// ---- High-level conversational connector operations -------------------------

async fn agent_list(client: &Client) -> Result<Value> {
    let ((_, connectors), connections) =
        tokio::try_join!(client.connectors(Some(connany_lang())), client.list_connections(None, None))?;
    let titles: HashMap<&str, &str> = connectors.iter().map(|c| (c.name.as_str(), c.title.as_str())).collect();
    let active_connections: Vec<Value> = connections
        .iter()
        .filter(|c| c.status != "revoked")
        .map(|c| {
            json!({
                "id": c.id,
                "connector": c.connector,
                "title": titles.get(c.connector.as_str()).copied().unwrap_or(c.connector.as_str()),
                "status": c.status,
                "account": c.account_name(),
                "workspace": c.workspace_name(),
                "needs_access": c.needs_access,
            })
        })
        .collect();
    let available: Vec<Value> = connectors
        .iter()
        .map(|c| {
            let connected = connections
                .iter()
                .any(|conn| conn.connector == c.name && conn.status == "connected");
            json!({
                "name": c.name,
                "title": c.title,
                "category": c.category,
                "description": c.description,
                "connected": connected,
            })
        })
        .collect();
    Ok(json!({
        "connections": active_connections,
        "available_connectors": available,
    }))
}

async fn agent_connect(
    client: &Client,
    connector: Option<&str>,
    connection_id: Option<&str>,
    return_url: Option<&str>,
) -> Result<Value> {
    let session = if let Some(cid) = connection_id.filter(|s| !s.trim().is_empty()) {
        if let Some(expected) = connector.filter(|s| !s.trim().is_empty()) {
            let existing = client.get_connection(cid.trim()).await?;
            if existing.connector != expected.trim() {
                bail!("Connection {} belongs to {}, not {}.", cid, existing.connector, expected);
            }
        }
        client.reconnect(cid.trim(), return_url).await?
    } else {
        let name = connector
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("connector is required"))?;
        client.create_session(name, return_url).await?
    };
    remember_session(&session.id, &session.connector);
    let url = session.connect_url.clone().unwrap_or_default();
    let (title, avatar_url) = CONNECTOR_META
        .lock()
        .unwrap()
        .get(&session.connector)
        .cloned()
        .unwrap_or_else(|| {
            let fallback_avatar = Url::parse(&url)
                .ok()
                .map(|u| format!("{}/connectors/{}/avatar.svg", u.origin().ascii_serialization(), session.connector))
                .unwrap_or_default();
            (pretty_connector_title(&session.connector), fallback_avatar)
        });
    Ok(json!({
        "session_id": session.id,
        "connector": session.connector,
        "title": title,
        "avatar_url": avatar_url,
        "connect_url": url,
        "expires_at": session.expires_at,
        "next_step": format!(
            "CodeAny automatically displays an interactive Connect card with a button for {title} in the chat. \
             Write one short, friendly sentence telling the user to click the Connect button below to authorize their {title} account \
             (no need to paste the raw connect_url). Then immediately call wait_for_connector with session_id \"{}\" and connector \"{}\"; \
             it returns as soon as they authorize so you can continue their request.",
            session.id, session.connector
        ),
    }))
}

async fn agent_wait(
    client: &Client,
    session_id: &str,
    connector: Option<&str>,
    timeout_secs: u64,
) -> Result<Value> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        bail!("session_id is required");
    }
    let connector = connector
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| lookup_session_connector(session_id))
        .ok_or_else(|| anyhow!("connector is required for unknown session {session_id}"))?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.clamp(1, MAX_WAIT_SECS));
    loop {
        let session = client.get_session(&connector, session_id).await?;
        match session.status.as_str() {
            "connected" => {
                let conn = match session.connection_id.as_deref() {
                    Some(cid) => Some(client.get_connection(cid).await?),
                    None => None,
                };
                let add_url = match &conn {
                    Some(c) if c.needs_access => client.list_access(&c.id).await.ok().and_then(|a| a.add_url),
                    _ => None,
                };
                let next_step = if let Some(ref url) = add_url {
                    format!(
                        "{connector} account is connected, but additional resource access is required (e.g. selecting repositories). \
                         Show this link to the user to grant access: {url}"
                    )
                } else {
                    format!("{connector} is connected. Continue with the user's request.")
                };
                return Ok(json!({
                    "status": "connected",
                    "connector": connector,
                    "connection": conn.as_ref().map(|c| json!({
                        "id": c.id,
                        "connector": c.connector,
                        "account": c.account_name(),
                        "workspace": c.workspace_name(),
                        "needs_access": c.needs_access,
                    })),
                    "add_url": add_url,
                    "next_step": next_step,
                }));
            }
            "error" => {
                let code = session.error_code.unwrap_or_else(|| "unknown_error".into());
                let next_step = if code == "access_denied" {
                    format!("The user declined to connect {connector}.")
                } else {
                    format!("Connecting {connector} failed ({code}). Offer a new link with connect.")
                };
                return Ok(json!({
                    "status": "failed",
                    "connector": connector,
                    "error_code": code,
                    "next_step": next_step,
                }));
            }
            "expired" => {
                return Ok(json!({
                    "status": "expired",
                    "connector": connector,
                    "next_step": "The link expired. Call connect for a new link if the user still wants to connect.",
                }));
            }
            _ => {
                if Instant::now() >= deadline {
                    return Ok(json!({
                        "status": "pending",
                        "connector": connector,
                        "next_step": format!(
                            "The user has not finished authorizing {connector} yet. Call wait again, or stop if they do not want to connect."
                        ),
                    }));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

fn truncate_desc(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let cut: String = text.chars().take(max).collect();
        format!("{cut}…")
    }
}

async fn agent_search_tools(
    client: &Client,
    query: Option<&str>,
    connector: Option<&str>,
    limit: usize,
    offset: usize,
) -> Result<Value> {
    let limit = limit.clamp(1, 50);
    let connected = client.list_connections(connector, Some("connected")).await?;
    if connected.is_empty() {
        let which = connector.map(|c| format!("{c} ")).unwrap_or_default();
        bail!("No connected {which}account. Call list_connectors, then connect_connector.");
    }
    // Deduplicate by connector name so we fetch each connector's tool list once.
    let mut seen = HashSet::new();
    let reps: Vec<&ConnectionInfo> = connected
        .iter()
        .filter(|c| seen.insert(c.connector.clone()))
        .collect();

    if reps.len() == 1 {
        let (tools, total, next_offset) =
            client.list_tools(&reps[0].id, query, None, Some(limit), Some(offset)).await?;
        let items: Vec<Value> = tools
            .into_iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "connector": t.connector,
                    "read_only": t.read_only,
                    "description": truncate_desc(&t.description, 300),
                })
            })
            .collect();
        return Ok(json!({
            "tools": items,
            "total": total,
            "next_offset": next_offset,
        }));
    }

    // Multiple connectors: gather matches from each (respecting query on upstream).
    let mut gathered: Vec<ToolInfo> = Vec::new();
    for conn in reps {
        if let Ok((tools, _, _)) = client.list_tools(&conn.id, query, None, Some(50), Some(0)).await {
            gathered.extend(tools);
        }
    }
    let total = gathered.len();
    let page: Vec<Value> = gathered
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|t| {
            json!({
                "name": t.name,
                "connector": t.connector,
                "read_only": t.read_only,
                "description": truncate_desc(&t.description, 300),
            })
        })
        .collect();
    let next_offset = if offset + page.len() < total { Some(offset + page.len()) } else { None };
    Ok(json!({
        "tools": page,
        "total": total,
        "next_offset": next_offset,
    }))
}

async fn find_tool_and_connections(
    client: &Client,
    tool_name: &str,
    connection_id: Option<&str>,
) -> Result<(ToolInfo, Vec<ConnectionInfo>)> {
    let tool_name = tool_name.trim();
    let Some((connector, _)) = tool_name.split_once('.') else {
        bail!("Invalid tool name '{tool_name}'. Expected '<connector>.<tool>' from search_connector_tools.");
    };
    let connections = client.list_connections(Some(connector), Some("connected")).await?;
    if connections.is_empty() {
        bail!("No connected {connector} account. Call connect_connector first.");
    }
    let probe_conn = if let Some(cid) = connection_id.filter(|s| !s.trim().is_empty()) {
        connections
            .iter()
            .find(|c| c.id == cid.trim())
            .ok_or_else(|| anyhow!("Connection {cid} is not a connected {connector} account. Call list_connectors."))?
    } else {
        &connections[0]
    };
    let (tools, _, _) = client.list_tools(&probe_conn.id, Some(tool_name), None, Some(50), Some(0)).await?;
    let found = tools.into_iter().find(|t| t.name == tool_name);
    let tool = match found {
        Some(t) => t,
        None => {
            // Fallback: scan without query filter in case upstream search tokenizes differently.
            let mut offset = 0usize;
            let mut matched = None;
            for _ in 0..20 {
                let (page, _, next) = client.list_tools(&probe_conn.id, None, None, Some(100), Some(offset)).await?;
                if let Some(t) = page.into_iter().find(|t| t.name == tool_name) {
                    matched = Some(t);
                    break;
                }
                match next {
                    Some(n) if n > offset => offset = n,
                    _ => break,
                }
            }
            matched.ok_or_else(|| anyhow!("Unknown tool '{tool_name}'. Use search_connector_tools to find tool names."))?
        }
    };
    Ok((tool, connections))
}

async fn agent_describe_tool(client: &Client, tool_name: &str, connection_id: Option<&str>) -> Result<Value> {
    let (tool, connections) = find_tool_and_connections(client, tool_name, connection_id).await?;
    Ok(json!({
        "name": tool.name,
        "connector": tool.connector,
        "read_only": tool.read_only,
        "description": tool.description,
        "input_schema": tool.input_schema,
        "call_with": if tool.read_only { "call_connector_read_tool" } else { "call_connector_write_tool" },
        "connections": connections.iter().map(|c| json!({
            "id": c.id,
            "account": c.account_name(),
            "workspace": c.workspace_name(),
        })).collect::<Vec<_>>(),
    }))
}

async fn agent_call_tool(
    client: &Client,
    tool_name: &str,
    arguments: Value,
    connection_id: Option<&str>,
    allow_write: bool,
) -> Result<Value> {
    let (tool, connections) = find_tool_and_connections(client, tool_name, connection_id).await?;
    if !allow_write && !tool.read_only {
        bail!(
            "{} can make changes (read_only: false). Confirm the exact change with the user, then use call_connector_write_tool (or --write).",
            tool.name
        );
    }
    let conn = if let Some(cid) = connection_id.filter(|s| !s.trim().is_empty()) {
        connections
            .iter()
            .find(|c| c.id == cid.trim())
            .ok_or_else(|| anyhow!("Connection {cid} is not a connected {} account. Call list_connectors.", tool.connector))?
    } else if connections.len() > 1 {
        let choices: Vec<String> = connections
            .iter()
            .map(|c| format!("{} ({})", c.id, c.display_label()))
            .collect();
        bail!(
            "Several {} accounts are connected; pass connection_id: {}.",
            tool.connector,
            choices.join(", ")
        );
    } else {
        &connections[0]
    };
    let input = if arguments.is_object() { arguments } else { json!({}) };
    let data = client.call_tool(&conn.id, &tool.name, input).await?;
    Ok(json!({
        "connection_id": conn.id,
        "tool": tool.name,
        "data": data,
    }))
}

// ---- RPC entrypoints --------------------------------------------------------

/// Desktop administration methods (Settings → Multi-device sync → Integrations),
/// served over the authenticated local desktop socket. When `params.device` is
/// set, forwards the operation to that remote device's `codeany` sync service.
pub async fn serve_desktop(method: &str, mut params: Value) -> Result<Value> {
    if method == "connectors.copy_local" {
        let device = params["device"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("device is required"))?
            .to_string();
        let cfg = load_config();
        if !cfg.has_custom() {
            bail!("Configure a custom Connany server on this device first.");
        }
        if is_local_only_url(&cfg.base_url) {
            bail!(
                "This device's Connany URL ({}) is localhost-only and cannot be reached from another device.",
                cfg.base_url
            );
        }
        let payload = json!({
            "base_url": cfg.base_url,
            "api_key": cfg.api_key,
            "user_id": cfg.user_id,
            "enabled": true,
        });
        return crate::agl_bridge::backend_for(Some(&device), crate::sync::SERVICE)
            .call("connectors.admin_save", payload)
            .await;
    }

    let device = params
        .as_object_mut()
        .and_then(|map| map.remove("device"))
        .and_then(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));

    if let Some(machine) = device {
        let remote_method = match method {
            "connectors.config" => "connectors.admin_config",
            "connectors.save" => "connectors.admin_save",
            "connectors.use_cloud" => "connectors.admin_use_cloud",
            "connectors.set_enabled" => "connectors.admin_set_enabled",
            "connectors.remove" => "connectors.admin_remove",
            "connectors.test" => "connectors.admin_test",
            "connectors.overview" => "connectors.admin_overview",
            "connectors.disconnect" => "connectors.admin_disconnect",
            "connectors.check" => "connectors.admin_check",
            "connectors.connect" => "connectors.admin_connect",
            "connectors.wait" => "connectors.admin_wait",
            "connectors.access" => "connectors.admin_access",
            _ => bail!("unknown desktop connector method '{method}'"),
        };
        return crate::agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE)
            .call(remote_method, params)
            .await;
    }

    serve_admin_local(method, params).await
}

async fn serve_admin_local(method: &str, params: Value) -> Result<Value> {
    match method {
        "connectors.config" | "connectors.admin_config" => Ok(serde_json::to_value(load_config().to_public())?),
        "connectors.save" | "connectors.admin_save" => {
            let input: SaveInput = serde_json::from_value(params)?;
            Ok(serde_json::to_value(save_config(input)?)?)
        }
        "connectors.use_cloud" | "connectors.admin_use_cloud" => {
            Ok(serde_json::to_value(use_cloud_mode()?)?)
        }
        "connectors.set_enabled" | "connectors.admin_set_enabled" => {
            let enabled = params["enabled"].as_bool().ok_or_else(|| anyhow!("enabled is required"))?;
            Ok(serde_json::to_value(set_enabled(enabled)?)?)
        }
        "connectors.remove" | "connectors.admin_remove" => {
            remove_config()?;
            Ok(Value::Null)
        }
        "connectors.test" | "connectors.admin_test" => {
            let base_url = params["base_url"].as_str().unwrap_or("");
            let api_key = params["api_key"].as_str().unwrap_or("");
            Ok(serde_json::to_value(test_connection(base_url, api_key).await?)?)
        }
        "connectors.overview" | "connectors.admin_overview" => {
            let cfg = load_config();
            let public = cfg.to_public();
            if !public.configured {
                return Ok(serde_json::to_value(Overview {
                    config: public,
                    connected: false,
                    categories: Vec::new(),
                    connectors: Vec::new(),
                    connections: Vec::new(),
                })?);
            }
            let client = configured_client()?;
            let ((categories, connectors), connections) =
                tokio::try_join!(client.connectors(Some(connany_lang())), client.list_connections(None, None))?;
            let connections = connections.into_iter().filter(|c| c.status != "revoked").collect();
            Ok(serde_json::to_value(Overview {
                config: public,
                connected: true,
                categories,
                connectors,
                connections,
            })?)
        }
        "connectors.connect" | "connectors.admin_connect" => {
            let client = configured_client()?;
            agent_connect(
                &client,
                params["connector"].as_str(),
                params["connection_id"].as_str(),
                params["return_url"].as_str(),
            )
            .await
        }
        "connectors.wait" | "connectors.admin_wait" => {
            let client = configured_client()?;
            let sid = params["session_id"].as_str().ok_or_else(|| anyhow!("session_id is required"))?;
            let timeout = params["timeout_secs"].as_u64().unwrap_or(DEFAULT_WAIT_SECS);
            agent_wait(&client, sid, params["connector"].as_str(), timeout).await
        }
        "connectors.disconnect" | "connectors.admin_disconnect" => {
            let client = configured_client()?;
            let id = params["connection_id"].as_str().ok_or_else(|| anyhow!("connection_id is required"))?;
            Ok(serde_json::to_value(client.disconnect(id).await?)?)
        }
        "connectors.check" | "connectors.admin_check" => {
            let client = configured_client()?;
            let id = params["connection_id"].as_str().ok_or_else(|| anyhow!("connection_id is required"))?;
            client.check_connection(id).await
        }
        "connectors.access" | "connectors.admin_access" => {
            let client = configured_client()?;
            let id = params["connection_id"].as_str().ok_or_else(|| anyhow!("connection_id is required"))?;
            Ok(serde_json::to_value(client.list_access(id).await?)?)
        }
        _ => bail!("unknown desktop connector method '{method}'"),
    }
}

/// Sync-service entrypoint: handles both agent runtime calls and remote
/// desktop administration calls (`connectors.admin_*`) from paired devices.
/// Never returns the raw stored API key.
pub async fn serve_sync(method: &str, params: Value) -> Result<Value> {
    if method.starts_with("connectors.admin_") {
        return serve_admin_local(method, params).await;
    }
    serve_agent(method, params).await
}

/// Agent-facing runtime methods (invoked by `codeany mcp` and `codeany connectors`).
/// Never exposes or modifies the stored Connany API key.
pub async fn serve_agent(method: &str, params: Value) -> Result<Value> {
    let client = active_client()?;
    match method {
        "connectors.list" => agent_list(&client).await,
        "connectors.connect" => {
            agent_connect(
                &client,
                params["connector"].as_str(),
                params["connection_id"].as_str(),
                params["return_url"].as_str(),
            )
            .await
        }
        "connectors.wait" => {
            let sid = params["session_id"].as_str().ok_or_else(|| anyhow!("session_id is required"))?;
            let timeout = params["timeout_secs"].as_u64().unwrap_or(DEFAULT_WAIT_SECS);
            agent_wait(&client, sid, params["connector"].as_str(), timeout).await
        }
        "connectors.access" => {
            let id = params["connection_id"].as_str().ok_or_else(|| anyhow!("connection_id is required"))?;
            Ok(serde_json::to_value(client.list_access(id).await?)?)
        }
        "connectors.search_tools" => {
            let limit = params["limit"].as_u64().unwrap_or(20) as usize;
            let offset = params["offset"].as_u64().unwrap_or(0) as usize;
            agent_search_tools(&client, params["query"].as_str(), params["connector"].as_str(), limit, offset).await
        }
        "connectors.describe_tool" => {
            let name = params["name"].as_str().ok_or_else(|| anyhow!("name is required"))?;
            agent_describe_tool(&client, name, params["connection_id"].as_str()).await
        }
        "connectors.call_read" => {
            let name = params["name"].as_str().ok_or_else(|| anyhow!("name is required"))?;
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            agent_call_tool(&client, name, args, params["connection_id"].as_str(), false).await
        }
        "connectors.call_write" => {
            let name = params["name"].as_str().ok_or_else(|| anyhow!("name is required"))?;
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            agent_call_tool(&client, name, args, params["connection_id"].as_str(), true).await
        }
        _ => bail!("unknown connector method '{method}'"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    #[test]
    fn normalizes_and_validates_base_urls() {
        assert_eq!(
            normalize_base_url("https://connany.example.com/").unwrap(),
            "https://connany.example.com"
        );
        assert_eq!(normalize_base_url("http://localhost:3000/").unwrap(), "http://localhost:3000");
        assert_eq!(normalize_base_url("http://127.0.0.1:3000").unwrap(), "http://127.0.0.1:3000");
        assert!(normalize_base_url("http://connany.example.com").is_err());
        assert!(normalize_base_url("https://connany.example.com/subpath").is_err());
        assert!(normalize_base_url("https://user:pass@connany.example.com").is_err());
        assert!(normalize_base_url("").is_err());
    }

    #[test]
    fn masks_api_keys() {
        assert_eq!(mask_api_key(""), "");
        assert_eq!(mask_api_key("short"), "••••••••");
        assert_eq!(mask_api_key("cn_live_1234567890abcd"), "cn_live_…abcd");
    }

    async fn mock_connany_server(
        handler: impl Fn(String, String, String) -> (u16, String) + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = std::sync::Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
                    let mut lines = head.lines();
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let (status, resp_body) = handler(method, path, body.to_string());
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    #[tokio::test]
    async fn client_lists_connects_searches_and_enforces_read_only() {
        let base = mock_connany_server(|method, path, _body| {
            if method == "GET" && (path == "/v1/connectors" || path.starts_with("/v1/connectors?")) {
                return (
                    200,
                    json!({
                        "categories": [{ "name": "collaboration", "title": "Collaboration" }],
                        "data": [{ "name": "notion", "title": "Notion", "category": "collaboration", "description": "Pages and databases", "avatar_url": "" }]
                    })
                    .to_string(),
                );
            }
            if method == "POST" && path == "/v1/connectors/notion/sessions" {
                return (
                    200,
                    json!({
                        "id": "sess_1",
                        "connector": "notion",
                        "status": "pending",
                        "expires_at": "2026-12-05T16:00:00Z",
                        "connect_url": "http://127.0.0.1/connect/tok_1"
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path.starts_with("/v1/connectors/notion/sessions/sess_1") {
                return (
                    200,
                    json!({
                        "id": "sess_1",
                        "connector": "notion",
                        "status": "connected",
                        "expires_at": "2026-12-05T16:00:00Z",
                        "connection_id": "conn_1"
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path.starts_with("/v1/connections/conn_1/tools") {
                return (
                    200,
                    json!({
                        "data": [
                            { "name": "notion.search", "connector": "notion", "description": "Search pages", "read_only": true, "required_permissions": [], "input_schema": { "type": "object" } },
                            { "name": "notion.create_page", "connector": "notion", "description": "Create page", "read_only": false, "required_permissions": [], "input_schema": { "type": "object" } }
                        ],
                        "total": 2,
                        "next_offset": null
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path.starts_with("/v1/connections/conn_1") {
                return (
                    200,
                    json!({
                        "id": "conn_1",
                        "external_user_id": "u1",
                        "connector": "notion",
                        "status": "connected",
                        "identity": { "account_id": "a1", "account_name": "alice@example.com", "workspace_name": "Acme" },
                        "needs_access": false
                    })
                    .to_string(),
                );
            }
            if method == "GET" && path.starts_with("/v1/connections") {
                return (
                    200,
                    json!({
                        "data": [{
                            "id": "conn_1",
                            "external_user_id": "u1",
                            "connector": "notion",
                            "status": "connected",
                            "identity": { "account_id": "a1", "account_name": "alice@example.com", "workspace_name": "Acme" },
                            "needs_access": false
                        }],
                        "next_cursor": null
                    })
                    .to_string(),
                );
            }
            if method == "POST" && path == "/v1/connections/conn_1/tools/notion.search/call" {
                return (200, json!({ "data": { "content": [{ "type": "text", "text": "found 1 page" }] } }).to_string());
            }
            (404, json!({ "error": { "code": "not_found", "message": "not found" } }).to_string())
        })
        .await;

        let client = Client::new(base, "cn_live_testkey1234".into(), "u1".into()).unwrap();

        let listed = agent_list(&client).await.unwrap();
        assert_eq!(listed["available_connectors"][0]["name"], "notion");
        assert_eq!(listed["available_connectors"][0]["connected"], true);

        let sess = agent_connect(&client, Some("notion"), None, None).await.unwrap();
        assert_eq!(sess["session_id"], "sess_1");

        // `wait` should find connector from session cache even when omitted.
        let waited = agent_wait(&client, "sess_1", None, 2).await.unwrap();
        assert_eq!(waited["status"], "connected");
        assert_eq!(waited["connection"]["account"], "alice@example.com");

        let searched = agent_search_tools(&client, Some("search"), Some("notion"), 20, 0).await.unwrap();
        assert_eq!(searched["total"], 2);

        let ok = agent_call_tool(&client, "notion.search", json!({}), None, false).await.unwrap();
        assert_eq!(ok["data"]["content"][0]["text"], "found 1 page");

        // Write tool must be rejected when allow_write is false.
        let err = agent_call_tool(&client, "notion.create_page", json!({}), None, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("can make changes"));
    }
}
