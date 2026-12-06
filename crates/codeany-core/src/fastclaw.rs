//! FastClaw Cloud Agent integration: store FastClaw Base URL and API Key in
//! CodeAny's unified `integrations` SQLite table (`provider = "fastclaw"`),
//! discover accessible cloud agents via `GET /v1/agents`, and stream turns via
//! `POST /v1/chat/completions`.

use std::{
    net::IpAddr,
    path::Path,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

pub const PROVIDER: &str = "fastclaw";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const CHAT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_AGENT_PAGES: usize = 20;
const MAX_INLINE_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_DOWNLOAD_FILE_BYTES: usize = 25 * 1024 * 1024;

/// Persisted in CodeAny's `integrations` SQLite table under `provider = "fastclaw"`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Config {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(skip)]
    pub persisted: bool,
}

impl Config {
    pub fn is_configured(&self) -> bool {
        !self.base_url.trim().is_empty() && !self.api_key.trim().is_empty()
    }

    pub fn to_public(&self) -> PublicConfig {
        PublicConfig {
            configured: self.is_configured(),
            enabled: self.is_configured() && self.enabled,
            base_url: self.base_url.clone(),
            has_api_key: !self.api_key.trim().is_empty(),
            api_key_hint: mask_api_key(&self.api_key),
        }
    }
}

/// Safe view of the FastClaw configuration returned to the desktop UI.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicConfig {
    pub configured: bool,
    pub enabled: bool,
    pub base_url: String,
    pub has_api_key: bool,
    pub api_key_hint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SaveInput {
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// One cloud agent returned by FastClaw `GET /v1/agents`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAgent {
    pub id: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl RemoteAgent {
    /// Human-facing name (`display_name`, falling back to `name` or `id`).
    pub fn title(&self) -> String {
        let display = self.display_name.trim();
        if !display.is_empty() {
            return display.to_string();
        }
        let name = self.name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
        self.id.clone()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Overview {
    pub config: PublicConfig,
    /// True only when FastClaw answered `GET /v1/agents` successfully.
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub agents: Vec<RemoteAgent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducedFile {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub content_type: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub data_url: String,
}

/// Incremental events emitted while streaming a FastClaw chat completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamEvent {
    TextDelta(String),
    Reasoning(String),
    ToolStart { id: String, name: String },
    ToolEnd { id: String, ok: bool },
    Files(Vec<ProducedFile>),
}

/// Summary returned when a FastClaw streaming turn completes.
#[derive(Clone, Debug, Default)]
pub struct StreamOutcome {
    pub model: Option<String>,
    pub files: Vec<ProducedFile>,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            write!(f, "FastClaw error ({}, {})", self.status, self.code)
        } else if self.code.is_empty() {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{}: {}", self.code, self.message)
        }
    }
}

impl std::error::Error for ApiError {}

/// Build a Docker-bind-mount-safe FastClaw session key.
/// FastClaw maps `X-Fastclaw-Session-Key` directly to a workspace session directory
/// mounted into Docker (`.../sessions/<key>:/workspace:rw`), so colons (`:`) break
/// Docker's `-v` mount spec with `too many colons`.
pub fn session_key(chat_id: u64, thread_id: u64) -> String {
    format!("codeany-{chat_id}-{thread_id}")
}

/// Sanitize a FastClaw session key to ASCII `[A-Za-z0-9_-]` so it is safe in
/// filesystem paths and Docker bind-mount specs.
pub fn sanitize_session_key(raw: &str) -> String {
    let sanitized: String = raw
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '-' })
        .collect();
    let trimmed = sanitized.trim_matches('-');
    if trimmed.is_empty() {
        "codeany".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Mask a FastClaw API key for display (e.g. `fc_a1…9f2b`).
pub fn mask_api_key(key: &str) -> String {
    let key = key.trim();
    if key.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "••••••••".to_string();
    }
    let prefix_len = if key.starts_with("fc_") { 5 } else { 4 };
    let prefix: String = chars.iter().take(prefix_len).collect();
    let suffix: String = chars.iter().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{prefix}…{suffix}")
}

fn is_local_or_private_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(host)) => {
            let lower = host.to_ascii_lowercase();
            lower == "localhost" || lower.ends_with(".local") || !lower.contains('.')
        }
        Some(Host::Ipv4(ip)) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                // Tailscale / CGNAT 100.64.0.0/10
                || (ip.octets()[0] == 100 && (ip.octets()[1] & 0b1100_0000) == 0b0100_0000)
        }
        Some(Host::Ipv6(ip)) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || matches!(IpAddr::V6(ip), IpAddr::V6(v) if v.is_loopback())
        }
        None => false,
    }
}

/// Validate and normalize a FastClaw Base URL.
/// Strips trailing slashes and an optional trailing `/v1`.
pub fn normalize_base_url(raw: &str) -> Result<String> {
    let mut trimmed = raw.trim().trim_end_matches('/').to_string();
    if trimmed.is_empty() {
        bail!("FastClaw Base URL is required.");
    }
    if let Some(stripped) = trimmed.strip_suffix("/v1") {
        trimmed = stripped.trim_end_matches('/').to_string();
    }
    let parsed = Url::parse(&trimmed).context("Invalid FastClaw Base URL.")?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        bail!("FastClaw Base URL must not include credentials, query parameters, or fragments.");
    }
    match parsed.scheme() {
        "https" => {}
        "http" if is_local_or_private_host(&parsed) => {}
        "http" => {
            bail!("FastClaw Base URL must use HTTPS (HTTP is only allowed for localhost or private network addresses).")
        }
        _ => bail!("FastClaw Base URL must start with https:// or http://."),
    }
    let path = parsed.path().trim_end_matches('/');
    let origin = parsed.origin().ascii_serialization();
    if path.is_empty() {
        Ok(origin)
    } else {
        Ok(format!("{origin}{path}"))
    }
}

fn config_from_record(rec: crate::db::IntegrationRecord) -> Config {
    let base_url = rec.config["base_url"].as_str().unwrap_or("").to_string();
    let api_key = rec.secrets["api_key"].as_str().unwrap_or("").to_string();
    Config {
        enabled: rec.enabled,
        base_url,
        api_key,
        persisted: true,
    }
}

fn persist_config(cfg: &Config) -> Result<()> {
    let db = crate::db::Db::open(&crate::paths::database())
        .context("could not open CodeAny database")?;
    let config = json!({ "base_url": cfg.base_url });
    let secrets = json!({ "api_key": cfg.api_key });
    db.save_integration(PROVIDER, cfg.enabled, &config, &secrets)
        .context("could not save FastClaw integration")?;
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
    if !cfg.is_configured() {
        bail!("FastClaw is not configured yet.");
    }
    cfg.enabled = enabled;
    cfg.persisted = true;
    persist_config(&cfg)?;
    Ok(cfg.to_public())
}

pub fn remove_config() -> Result<()> {
    let db = crate::db::Db::open(&crate::paths::database())
        .context("could not open CodeAny database")?;
    db.delete_integration(PROVIDER)
        .context("could not remove FastClaw integration")?;
    Ok(())
}

/// Resolve and verify credentials from `SaveInput`, persist them, and return the
/// resulting `Overview` (including the fetched agent list).
pub async fn save_and_connect(input: SaveInput) -> Result<Overview> {
    let existing = load_config();
    let base_url = normalize_base_url(&input.base_url)?;
    let api_key = if !input.api_key.trim().is_empty() {
        input.api_key.trim().to_string()
    } else if !existing.api_key.trim().is_empty() {
        existing.api_key.clone()
    } else {
        bail!("FastClaw API Key is required.");
    };
    let enabled = input.enabled.unwrap_or(true);
    let client = Client::new(base_url.clone(), api_key.clone())?;
    let agents = client.list_agents().await?;
    let cfg = Config {
        enabled,
        base_url,
        api_key,
        persisted: true,
    };
    persist_config(&cfg)?;
    Ok(Overview {
        config: cfg.to_public(),
        connected: true,
        agents,
    })
}

pub fn active_client() -> Result<Client> {
    let cfg = load_config();
    if !cfg.is_configured() {
        bail!("FastClaw is not configured. Add Base URL and API Key in Settings → Integrations → Cloud Agent.");
    }
    if !cfg.enabled {
        bail!("FastClaw Cloud Agent is disabled in Settings → Integrations → Cloud Agent.");
    }
    Client::new(cfg.base_url, cfg.api_key)
}

pub fn configured_client() -> Result<Client> {
    let cfg = load_config();
    if !cfg.is_configured() {
        bail!("FastClaw is not configured.");
    }
    Client::new(cfg.base_url, cfg.api_key)
}

#[derive(Clone)]
pub struct Client {
    base_url: String,
    api_key: String,
    http: reqwest::Client,
    stream_http: reqwest::Client,
}

impl Client {
    pub fn new(base_url: String, api_key: String) -> Result<Self> {
        let base_url = normalize_base_url(&base_url)?;
        let api_key = api_key.trim().to_string();
        if api_key.is_empty() {
            bail!("FastClaw API Key is required.");
        }
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(Policy::none())
            .build()
            .context("could not build HTTP client")?;
        let stream_http = reqwest::Client::builder()
            .connect_timeout(CHAT_CONNECT_TIMEOUT)
            .redirect(Policy::none())
            .build()
            .context("could not build streaming HTTP client")?;
        Ok(Self {
            base_url,
            api_key,
            http,
            stream_http,
        })
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// List all agents accessible to this API key via `GET /v1/agents`.
    pub async fn list_agents(&self) -> Result<Vec<RemoteAgent>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..MAX_AGENT_PAGES {
            let mut url = Url::parse(&self.endpoint("/v1/agents"))
                .context("invalid FastClaw agents URL")?;
            if let Some(c) = cursor.as_deref().filter(|s| !s.is_empty()) {
                url.query_pairs_mut().append_pair("cursor", c);
            }
            let resp = self
                .http
                .get(url)
                .bearer_auth(&self.api_key)
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .await
                .with_context(|| format!("could not reach FastClaw at {}", self.base_url))?;

            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(parse_api_error(status.as_u16(), &body));
            }
            let payload: Value = serde_json::from_str(&body)
                .context("FastClaw returned an unexpected response for /v1/agents")?;
            let agents_val = payload
                .get("agents")
                .cloned()
                .or_else(|| payload.get("data").cloned())
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let page: Vec<RemoteAgent> = serde_json::from_value(agents_val)
                .context("could not parse FastClaw agent list")?;
            for agent in page {
                if !all.iter().any(|existing: &RemoteAgent| existing.id == agent.id) {
                    all.push(agent);
                }
            }
            let has_more = payload["has_more"].as_bool().unwrap_or(false);
            let next = payload["next_cursor"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if has_more && next.is_some() {
                cursor = next;
            } else {
                break;
            }
        }

        Ok(all)
    }

    /// Stream a single chat turn via `POST /v1/chat/completions`.
    pub async fn stream_chat<F>(
        &self,
        agent_id: &str,
        session_key: &str,
        message: &str,
        image_paths: &[std::path::PathBuf],
        cancel: CancellationToken,
        mut on_event: F,
    ) -> Result<StreamOutcome>
    where
        F: FnMut(StreamEvent) + Send,
    {
        let mut images = Vec::new();
        for path in image_paths {
            if let Some(data_url) = encode_image_data_url(path) {
                images.push(data_url);
            }
        }

        let mut body = json!({
            "agent_id": agent_id,
            "stream": true,
            "messages": [{ "role": "user", "content": message }],
        });
        if !images.is_empty() {
            body["images"] = json!(images);
        }

        let session_key = sanitize_session_key(session_key);
        let request = self
            .stream_http
            .post(self.endpoint("/v1/chat/completions"))
            .bearer_auth(&self.api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .header("X-Fastclaw-Session-Key", &session_key)
            .json(&body);

        let mut resp = tokio::select! {
            _ = cancel.cancelled() => bail!("Interrupted"),
            res = request.send() => res.with_context(|| format!("could not reach FastClaw at {}", self.base_url))?,
        };

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(parse_api_error(status.as_u16(), &text));
        }

        // Non-streaming JSON fallback in case the server/proxy returned a complete response.
        if content_type.contains("application/json") {
            let text = tokio::select! {
                _ = cancel.cancelled() => bail!("Interrupted"),
                res = resp.text() => res.context("failed reading FastClaw response")?,
            };
            return parse_non_streaming_response(&text, &mut on_event);
        }

        let mut outcome = StreamOutcome::default();
        let mut buf: Vec<u8> = Vec::new();
        let mut done = false;

        while !done {
            let next = tokio::select! {
                _ = cancel.cancelled() => bail!("Interrupted"),
                chunk = resp.chunk() => chunk.context("FastClaw stream interrupted")?,
            };
            let Some(bytes) = next else { break };
            buf.extend_from_slice(&bytes);

            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let mut line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                if line_bytes.ends_with(b"\n") {
                    line_bytes.pop();
                }
                if line_bytes.ends_with(b"\r") {
                    line_bytes.pop();
                }
                let line = String::from_utf8_lossy(&line_bytes);
                if process_sse_line(&line, &mut outcome, &mut on_event)? {
                    done = true;
                    break;
                }
            }
        }

        if !done && !buf.is_empty() {
            let line = String::from_utf8_lossy(&buf);
            let _ = process_sse_line(line.trim_end_matches('\r'), &mut outcome, &mut on_event)?;
        }

        Ok(outcome)
    }

    /// Download a produced file URL returned by FastClaw, enforcing same-origin
    /// before attaching the Bearer token.
    pub async fn download_file(&self, file_url: &str) -> Result<Vec<u8>> {
        let base = Url::parse(&self.base_url).context("invalid base URL")?;
        let target = if file_url.starts_with('/') {
            base.join(file_url).context("invalid relative file URL")?
        } else {
            Url::parse(file_url).context("invalid file URL")?
        };
        if target.origin() != base.origin() {
            bail!("refusing to send FastClaw credentials to a different origin");
        }
        let resp = self
            .http
            .get(target)
            .bearer_auth(&self.api_key)
            .send()
            .await
            .context("could not download file from FastClaw")?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(parse_api_error(status.as_u16(), &body));
        }
        let bytes = resp.bytes().await.context("could not read file bytes")?;
        if bytes.len() > MAX_DOWNLOAD_FILE_BYTES {
            bail!("produced file exceeds size limit");
        }
        Ok(bytes.to_vec())
    }
}

fn parse_api_error(status: u16, body: &str) -> anyhow::Error {
    if let Ok(val) = serde_json::from_str::<Value>(body)
        && let Some(err) = val.get("error")
    {
        let code = err["code"].as_str().unwrap_or("").to_string();
        let message = err["message"].as_str().unwrap_or("").to_string();
        if !code.is_empty() || !message.is_empty() {
            return anyhow!(ApiError { status, code, message });
        }
    }
    let snippet: String = body.trim().chars().take(240).collect();
    if snippet.is_empty() {
        anyhow!("FastClaw returned HTTP {status}")
    } else {
        anyhow!("FastClaw returned HTTP {status}: {snippet}")
    }
}

fn parse_non_streaming_response<F>(body: &str, on_event: &mut F) -> Result<StreamOutcome>
where
    F: FnMut(StreamEvent),
{
    let val: Value = serde_json::from_str(body).context("invalid JSON response from FastClaw")?;
    if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
        let code = err["code"].as_str().unwrap_or("agent_error").to_string();
        let message = err["message"]
            .as_str()
            .unwrap_or("FastClaw agent error")
            .to_string();
        return Err(anyhow!(ApiError {
            status: 502,
            code,
            message,
        }));
    }
    let mut outcome = StreamOutcome {
        model: val["model"].as_str().map(str::to_string),
        files: Vec::new(),
    };
    if let Some(reasoning) = val["choices"][0]["message"]["reasoning_content"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        on_event(StreamEvent::Reasoning(reasoning.to_string()));
    }
    if let Some(content) = val["choices"][0]["message"]["content"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        on_event(StreamEvent::TextDelta(content.to_string()));
    }
    if let Some(files) = parse_files_field(val.get("files")) {
        outcome.files = files.clone();
        on_event(StreamEvent::Files(files));
    }
    Ok(outcome)
}

/// Process a single SSE line; returns `Ok(true)` when `[DONE]` is received.
pub(crate) fn process_sse_line<F>(
    line: &str,
    outcome: &mut StreamOutcome,
    on_event: &mut F,
) -> Result<bool>
where
    F: FnMut(StreamEvent),
{
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') {
        return Ok(false);
    }
    let Some(data) = trimmed.strip_prefix("data:") else {
        return Ok(false);
    };
    let data = data.trim();
    if data.is_empty() {
        return Ok(false);
    }
    if data == "[DONE]" {
        return Ok(true);
    }
    let val: Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };

    if let Some(model) = val["model"].as_str().filter(|s| !s.is_empty()) {
        outcome.model = Some(model.to_string());
    }

    if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
        let code = err["code"].as_str().unwrap_or("agent_error").to_string();
        let message = err["message"]
            .as_str()
            .unwrap_or("FastClaw agent failed")
            .to_string();
        return Err(anyhow!(ApiError {
            status: 502,
            code,
            message,
        }));
    }

    if let Some(tool) = val.get("tool").filter(|v| v.is_object()) {
        let id = tool["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("tool")
            .to_string();
        let name = tool["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("tool")
            .to_string();
        let status = tool["status"].as_str().unwrap_or("");
        match status {
            "running" | "started" | "in_progress" => {
                on_event(StreamEvent::ToolStart { id, name });
            }
            "done" | "completed" => {
                on_event(StreamEvent::ToolEnd { id, ok: true });
            }
            "error" | "failed" => {
                on_event(StreamEvent::ToolEnd { id, ok: false });
            }
            _ => {}
        }
    }

    if let Some(delta) = val["choices"].get(0).and_then(|c| c.get("delta")) {
        if let Some(reasoning) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            on_event(StreamEvent::Reasoning(reasoning.to_string()));
        }
        if let Some(content) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            on_event(StreamEvent::TextDelta(content.to_string()));
        }
    }

    if let Some(files) = parse_files_field(val.get("files")) {
        outcome.files = files.clone();
        on_event(StreamEvent::Files(files));
    }

    Ok(false)
}

fn parse_files_field(val: Option<&Value>) -> Option<Vec<ProducedFile>> {
    let arr = val?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let files: Vec<ProducedFile> = arr
        .iter()
        .filter_map(|v| serde_json::from_value::<ProducedFile>(v.clone()).ok())
        .collect();
    (!files.is_empty()).then_some(files)
}

fn encode_image_data_url(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    };
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() as usize > MAX_INLINE_IMAGE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:{mime};base64,{encoded}"))
}

// ---- Desktop & Sync RPC entrypoints ----------------------------------------

/// Authenticated local desktop RPC entrypoint (also forwards to a paired device
/// when `params["device"]` is set).
pub async fn serve_desktop(method: &str, mut params: Value) -> Result<Value> {
    let device = params
        .as_object_mut()
        .and_then(|map| map.remove("device"))
        .and_then(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));

    if let Some(machine) = device {
        let remote_method = match method {
            "fastclaw.config" => "fastclaw.admin_config",
            "fastclaw.save" => "fastclaw.admin_save",
            "fastclaw.set_enabled" => "fastclaw.admin_set_enabled",
            "fastclaw.remove" => "fastclaw.admin_remove",
            "fastclaw.overview" => "fastclaw.admin_overview",
            _ => bail!("unknown desktop fastclaw method '{method}'"),
        };
        return crate::agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE)
            .call(remote_method, params)
            .await;
    }

    serve_admin_local(method, params).await
}

/// Sync-service entrypoint for remote desktop administration (`fastclaw.admin_*`).
/// Never returns the raw stored API key.
pub async fn serve_sync(method: &str, params: Value) -> Result<Value> {
    if method.starts_with("fastclaw.admin_") {
        return serve_admin_local(method, params).await;
    }
    bail!("unknown fastclaw sync method '{method}'")
}

async fn serve_admin_local(method: &str, params: Value) -> Result<Value> {
    match method {
        "fastclaw.config" | "fastclaw.admin_config" => {
            Ok(serde_json::to_value(load_config().to_public())?)
        }
        "fastclaw.save" | "fastclaw.admin_save" => {
            let input: SaveInput = serde_json::from_value(params)?;
            Ok(serde_json::to_value(save_and_connect(input).await?)?)
        }
        "fastclaw.set_enabled" | "fastclaw.admin_set_enabled" => {
            let enabled = params["enabled"]
                .as_bool()
                .ok_or_else(|| anyhow!("enabled is required"))?;
            Ok(serde_json::to_value(set_enabled(enabled)?)?)
        }
        "fastclaw.remove" | "fastclaw.admin_remove" => {
            remove_config()?;
            Ok(Value::Null)
        }
        "fastclaw.overview" | "fastclaw.admin_overview" => {
            let cfg = load_config();
            let public = cfg.to_public();
            if !public.configured {
                return Ok(serde_json::to_value(Overview {
                    config: public,
                    connected: false,
                    agents: Vec::new(),
                })?);
            }
            if !public.enabled {
                return Ok(serde_json::to_value(Overview {
                    config: public,
                    connected: false,
                    agents: Vec::new(),
                })?);
            }
            let client = configured_client()?;
            let agents = client.list_agents().await?;
            Ok(serde_json::to_value(Overview {
                config: public,
                connected: true,
                agents,
            })?)
        }
        _ => bail!("unknown desktop fastclaw method '{method}'"),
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
            normalize_base_url("https://claw.example.com/").unwrap(),
            "https://claw.example.com"
        );
        assert_eq!(
            normalize_base_url("https://claw.example.com/v1/").unwrap(),
            "https://claw.example.com"
        );
        assert_eq!(
            normalize_base_url("https://claw.example.com/fastclaw/v1").unwrap(),
            "https://claw.example.com/fastclaw"
        );
        assert_eq!(
            normalize_base_url("http://localhost:18953/").unwrap(),
            "http://localhost:18953"
        );
        assert_eq!(
            normalize_base_url("http://127.0.0.1:18953").unwrap(),
            "http://127.0.0.1:18953"
        );
        assert_eq!(
            normalize_base_url("http://192.168.1.50:18953").unwrap(),
            "http://192.168.1.50:18953"
        );
        assert!(normalize_base_url("http://claw.example.com").is_err());
        assert!(normalize_base_url("https://user:pass@claw.example.com").is_err());
        assert!(normalize_base_url("").is_err());
    }

    #[test]
    fn masks_api_keys() {
        assert_eq!(mask_api_key(""), "");
        assert_eq!(mask_api_key("short"), "••••••••");
        assert_eq!(mask_api_key("fc_1234567890abcdef"), "fc_12…cdef");
    }

    #[test]
    fn formats_and_sanitizes_session_keys_without_colons() {
        assert_eq!(
            session_key(2542371575724450, 2543750067181606),
            "codeany-2542371575724450-2543750067181606"
        );
        assert!(!session_key(42, 99).contains(':'));
        assert_eq!(sanitize_session_key("codeany:42:99"), "codeany-42-99");
        assert_eq!(sanitize_session_key("codeany-42_99"), "codeany-42_99");
        assert_eq!(sanitize_session_key("../a:b/c"), "a-b-c");
        assert_eq!(sanitize_session_key(":::"), "codeany");
    }

    #[test]
    fn parses_fastclaw_sse_stream_events() {
        let mut outcome = StreamOutcome::default();
        let mut events = Vec::new();
        let lines = [
            "data: {\"model\":\"anthropic/claude-sonnet-4-5\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Thinking...\"}}]}",
            "data: {\"choices\":[{\"delta\":{}}],\"tool\":{\"id\":\"call_1\",\"name\":\"web_search\",\"status\":\"running\"}}",
            "data: {\"choices\":[{\"delta\":{}}],\"tool\":{\"id\":\"call_1\",\"name\":\"web_search\",\"status\":\"done\"}}",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}",
            "data: {\"choices\":[{\"delta\":{\"content\":\"world!\"}}],\"files\":[{\"name\":\"out.png\",\"path\":\"out.png\",\"size\":42,\"content_type\":\"image/png\",\"url\":\"https://claw.example.com/f\"}]}",
            "data: [DONE]",
        ];
        let mut done = false;
        for line in lines {
            done = process_sse_line(line, &mut outcome, &mut |ev| events.push(ev)).unwrap();
        }
        assert!(done);
        assert_eq!(outcome.model.as_deref(), Some("anthropic/claude-sonnet-4-5"));
        assert_eq!(outcome.files.len(), 1);
        assert_eq!(events.len(), 6);
        assert_eq!(events[0], StreamEvent::Reasoning("Thinking...".into()));
        assert_eq!(
            events[1],
            StreamEvent::ToolStart {
                id: "call_1".into(),
                name: "web_search".into()
            }
        );
        assert_eq!(
            events[2],
            StreamEvent::ToolEnd {
                id: "call_1".into(),
                ok: true
            }
        );
        assert_eq!(events[3], StreamEvent::TextDelta("Hello ".into()));
        assert_eq!(events[4], StreamEvent::TextDelta("world!".into()));
    }

    #[test]
    fn sse_error_chunk_returns_api_error() {
        let mut outcome = StreamOutcome::default();
        let err = process_sse_line(
            "data: {\"error\":{\"type\":\"server_error\",\"code\":\"agent_error\",\"message\":\"upstream timeout\"}}",
            &mut outcome,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("upstream timeout"));
    }

    #[tokio::test]
    async fn lists_agents_and_streams_chat_against_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // 1. GET /v1/agents
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("GET /v1/agents "));
            assert!(req.contains("authorization: Bearer fc_test_key_12345") || req.contains("Authorization: Bearer fc_test_key_12345"));
            let body = r#"{"agents":[{"id":"agt_1","display_name":"Research Bot","description":"Finds answers","model":"openai/gpt-5"}],"has_more":false}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            drop(sock);

            // 2. POST /v1/chat/completions
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("POST /v1/chat/completions "));
            assert!(req.to_ascii_lowercase().contains("x-fastclaw-session-key: codeany-42-99"));
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"Hi there\"}}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                sse.len(),
                sse
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = Client::new(format!("http://{addr}"), "fc_test_key_12345".into()).unwrap();
        let agents = client.list_agents().await.unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].id, "agt_1");
        assert_eq!(agents[0].title(), "Research Bot");

        let mut text = String::new();
        let _outcome = client
            .stream_chat(
                "agt_1",
                &session_key(42, 99),
                "hello",
                &[],
                CancellationToken::new(),
                |ev| {
                    if let StreamEvent::TextDelta(t) = ev {
                        text.push_str(&t);
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(text, "Hi there");
        server.await.unwrap();
    }
}
