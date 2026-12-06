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
const MAX_DOWNLOAD_REDIRECTS: usize = 5;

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

impl ProducedFile {
    /// Whether this produced file is a displayable image, inferred from its
    /// MIME type, `data_url`, or filename extension.
    pub fn is_image(&self) -> bool {
        let ct = self.content_type.trim().to_ascii_lowercase();
        if ct.starts_with("image/") && !ct.contains("svg") {
            return true;
        }
        let du = self.data_url.trim().to_ascii_lowercase();
        if du.starts_with("data:image/") && !du.starts_with("data:image/svg") {
            return true;
        }
        (!self.name.is_empty() && crate::threads::is_image_path(Path::new(&self.name)))
            || (!self.path.is_empty() && crate::threads::is_image_path(Path::new(&self.path)))
    }

    /// Decode an inline `data:...;base64,...` payload on this produced file.
    pub fn decode_data_url(&self) -> Option<Vec<u8>> {
        decode_data_url(&self.data_url).map(|(_, bytes)| bytes)
    }

    /// Infer a raster image extension from content_type, data_url, or magic bytes.
    pub fn inferred_image_ext(&self, bytes: &[u8]) -> Option<&'static str> {
        image_ext_for_mime(&self.content_type)
            .or_else(|| {
                decode_data_url_mime(&self.data_url).and_then(image_ext_for_mime)
            })
            .or_else(|| image_ext_from_bytes(bytes))
    }

    /// Candidate Markdown link/image target strings that a cloud agent might
    /// write when referring to this produced file.
    pub fn ref_candidates(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut push = |s: String| {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        };

        if !self.url.trim().is_empty() {
            let u = self.url.trim();
            push(u.to_string());
            if let Ok(parsed) = Url::parse(u) {
                push(parsed.path().to_string());
                if let Some(q) = parsed.query() {
                    push(format!("{}?{q}", parsed.path()));
                }
            }
        }
        if !self.data_url.trim().is_empty() {
            push(self.data_url.trim().to_string());
        }

        let raw_path = self.path.trim();
        let cleaned = raw_path
            .strip_prefix("sandbox:")
            .unwrap_or(raw_path)
            .strip_prefix("file://")
            .unwrap_or(raw_path)
            .trim_start_matches("./")
            .trim_start_matches('/');
        let rel = cleaned.strip_prefix("workspace/").unwrap_or(cleaned);
        let name = self.name.trim();
        let rel = if rel.is_empty() { name } else { rel };

        if !raw_path.is_empty() {
            push(raw_path.to_string());
        }
        if !rel.is_empty() {
            push(rel.to_string());
            push(format!("./{rel}"));
            push(format!("/{rel}"));
            push(format!("/workspace/{rel}"));
            push(format!("workspace/{rel}"));
            push(format!("./workspace/{rel}"));
            push(format!("file:///workspace/{rel}"));
            push(format!("sandbox:/workspace/{rel}"));
            push(format!("sandbox:/{rel}"));
            push(format!("sandbox:{rel}"));
        }
        if !name.is_empty() && name != rel {
            push(name.to_string());
            push(format!("./{name}"));
            push(format!("/{name}"));
            push(format!("/workspace/{name}"));
            push(format!("file:///workspace/{name}"));
            push(format!("sandbox:/workspace/{name}"));
            push(format!("sandbox:{name}"));
        }
        out
    }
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

    /// Whether a Markdown image URL points to this FastClaw server (same origin
    /// or a FastClaw API path) and should be fetched with FastClaw credentials.
    pub fn is_fastclaw_asset_url(&self, raw: &str) -> bool {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return false;
        }
        if trimmed.starts_with("/v1/") || trimmed.starts_with("/api/") {
            return true;
        }
        let Ok(base) = Url::parse(&self.base_url) else {
            return false;
        };
        let Ok(target) = Url::parse(trimmed) else {
            return false;
        };
        target.origin() == base.origin()
    }

    /// Download a produced file URL returned by FastClaw.
    ///
    /// Attaches the Bearer token ONLY for same-origin requests, follows up to
    /// `MAX_DOWNLOAD_REDIRECTS` redirects without leaking credentials across
    /// origins, and allows signed HTTPS cross-origin downloads (e.g. CDN/R2).
    pub async fn download_file(&self, file_url: &str) -> Result<Vec<u8>> {
        let base = Url::parse(&self.base_url).context("invalid base URL")?;
        let base_local = is_local_or_private_host(&base);
        let trimmed = file_url.trim();
        if trimmed.is_empty() {
            bail!("empty file URL");
        }
        let mut current = if trimmed.starts_with('/') {
            base.join(trimmed).context("invalid relative file URL")?
        } else if trimmed.contains("://") {
            Url::parse(trimmed).context("invalid file URL")?
        } else {
            let mut base_dir = base.clone();
            if !base_dir.path().ends_with('/') {
                let p = format!("{}/", base_dir.path());
                base_dir.set_path(&p);
            }
            base_dir.join(trimmed).context("invalid relative file URL")?
        };

        for hop in 0..=MAX_DOWNLOAD_REDIRECTS {
            let same_origin = current.origin() == base.origin();
            if !same_origin {
                if current.scheme() != "https" {
                    bail!("refusing insecure cross-origin file download");
                }
                if !base_local && is_local_or_private_host(&current) {
                    bail!("refusing cross-origin download from local or private host");
                }
            }
            let mut req = self.http.get(current.clone());
            if same_origin {
                req = req.bearer_auth(&self.api_key);
            }
            let resp = req
                .send()
                .await
                .context("could not download file from FastClaw")?;
            let status = resp.status();
            if status.is_redirection() {
                if hop == MAX_DOWNLOAD_REDIRECTS {
                    bail!("too many redirects downloading file from FastClaw");
                }
                let loc = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("redirect missing Location header"))?;
                current = current.join(loc).context("invalid redirect URL")?;
                continue;
            }
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                return Err(parse_api_error(status.as_u16(), &body));
            }
            if let Some(len) = resp.content_length()
                && len as usize > MAX_DOWNLOAD_FILE_BYTES
            {
                bail!("produced file exceeds size limit");
            }
            let bytes = resp.bytes().await.context("could not read file bytes")?;
            if bytes.len() > MAX_DOWNLOAD_FILE_BYTES {
                bail!("produced file exceeds size limit");
            }
            return Ok(bytes.to_vec());
        }
        bail!("could not download file from FastClaw")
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
    if let Some(files) = parse_files_field(
        val.get("files")
            .or_else(|| val["choices"].get(0).and_then(|c| c.get("message")).and_then(|m| m.get("files"))),
    ) {
        merge_produced_files(&mut outcome.files, &files);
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
            "done" | "completed" | "finished" | "success" | "succeeded" => {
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

    let files_val = val
        .get("files")
        .or_else(|| val["choices"].get(0).and_then(|c| c.get("delta")).and_then(|d| d.get("files")))
        .or_else(|| val["choices"].get(0).and_then(|c| c.get("message")).and_then(|m| m.get("files")));
    if let Some(files) = parse_files_field(files_val) {
        merge_produced_files(&mut outcome.files, &files);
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

fn merge_produced_files(dst: &mut Vec<ProducedFile>, incoming: &[ProducedFile]) {
    for file in incoming {
        let existing = dst.iter_mut().find(|prev| {
            (!file.path.is_empty() && prev.path == file.path)
                || (!file.url.is_empty() && prev.url == file.url)
                || (file.path.is_empty() && prev.path.is_empty() && !file.name.is_empty() && prev.name == file.name)
        });
        if let Some(prev) = existing {
            if prev.name.is_empty() && !file.name.is_empty() {
                prev.name = file.name.clone();
            }
            if prev.path.is_empty() && !file.path.is_empty() {
                prev.path = file.path.clone();
            }
            if prev.size == 0 && file.size > 0 {
                prev.size = file.size;
            }
            if prev.content_type.is_empty() && !file.content_type.is_empty() {
                prev.content_type = file.content_type.clone();
            }
            if prev.url.is_empty() && !file.url.is_empty() {
                prev.url = file.url.clone();
            }
            if prev.data_url.is_empty() && !file.data_url.is_empty() {
                prev.data_url = file.data_url.clone();
            }
        } else {
            dst.push(file.clone());
        }
    }
}

fn decode_data_url_mime(raw: &str) -> Option<&str> {
    let rest = raw.trim().strip_prefix("data:")?;
    let (meta, _) = rest.split_once(',')?;
    let mime = meta.split(';').next()?.trim();
    (!mime.is_empty()).then_some(mime)
}

/// Decode a `data:<mime>;base64,<payload>` URL into `(mime, bytes)`.
pub fn decode_data_url(raw: &str) -> Option<(String, Vec<u8>)> {
    let rest = raw.trim().strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let mut parts = meta.split(';');
    let mime = parts.next()?.trim().to_ascii_lowercase();
    let is_base64 = parts.any(|p| p.trim().eq_ignore_ascii_case("base64"));
    if mime.is_empty() || !is_base64 {
        return None;
    }
    let clean: String = payload.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if clean.is_empty() || clean.len() > (MAX_DOWNLOAD_FILE_BYTES / 3 + 2) * 4 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(clean.as_bytes()).ok()?;
    if bytes.is_empty() || bytes.len() > MAX_DOWNLOAD_FILE_BYTES {
        return None;
    }
    Some((mime, bytes))
}

pub fn image_ext_for_mime(mime: &str) -> Option<&'static str> {
    let base = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

pub fn image_ext_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    match image::guess_format(bytes).ok()? {
        image::ImageFormat::Png => Some("png"),
        image::ImageFormat::Jpeg => Some("jpg"),
        image::ImageFormat::Gif => Some("gif"),
        image::ImageFormat::WebP => Some("webp"),
        _ => None,
    }
}

/// Format a filesystem path as a CommonMark link/image destination.
pub fn format_markdown_dest(dest: &Path) -> String {
    let s = dest.to_string_lossy();
    if s.chars().any(|c| c.is_whitespace() || matches!(c, '(' | ')' | '<' | '>')) {
        format!("<{s}>")
    } else {
        s.into_owned()
    }
}

#[derive(Clone, Debug)]
struct MarkdownLinkTarget {
    is_image: bool,
    /// Byte range of the raw destination token inside `](...)` (including `<...>` if present).
    dest_range: std::ops::Range<usize>,
    /// Unwrapped destination URL/path string.
    url: String,
}

/// Scan Markdown text for `[...](dest)` and `![...](dest)` destinations while
/// skipping fenced code blocks and inline code spans.
fn scan_markdown_targets(text: &str) -> Vec<MarkdownLinkTarget> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut line_start = true;
    let mut fence: Option<(u8, usize)> = None;
    let mut out = Vec::new();

    while i < len {
        if line_start {
            let mut j = i;
            let mut indent = 0;
            while j < len && bytes[j] == b' ' && indent < 3 {
                j += 1;
                indent += 1;
            }
            if j < len && (bytes[j] == b'`' || bytes[j] == b'~') {
                let ch = bytes[j];
                let mut count = 0;
                while j + count < len && bytes[j + count] == ch {
                    count += 1;
                }
                if count >= 3 {
                    let line_end = text[j + count..].find('\n').map_or(len, |off| j + count + off + 1);
                    if let Some((fch, flen)) = fence {
                        if fch == ch && count >= flen && text[j + count..line_end].trim().is_empty() {
                            fence = None;
                        }
                    } else {
                        fence = Some((ch, count));
                    }
                    i = line_end;
                    line_start = true;
                    continue;
                }
            }
            if fence.is_some() {
                i = text[i..].find('\n').map_or(len, |off| i + off + 1);
                line_start = true;
                continue;
            }
        }

        let b = bytes[i];
        if b == b'\n' {
            i += 1;
            line_start = true;
            continue;
        }
        line_start = false;

        if b == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }

        // Skip inline code spans (`...`).
        if b == b'`' {
            let mut ticks = 0;
            while i + ticks < len && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            let mut k = i + ticks;
            let mut found = None;
            while k < len {
                if bytes[k] == b'`' {
                    let mut close = 0;
                    while k + close < len && bytes[k + close] == b'`' {
                        close += 1;
                    }
                    if close == ticks {
                        found = Some(k + close);
                        break;
                    }
                    k += close;
                } else {
                    k += 1;
                }
            }
            i = found.unwrap_or(i + ticks);
            continue;
        }

        if (b == b'!' && i + 1 < len && bytes[i + 1] == b'[') || b == b'[' {
            let is_image = b == b'!';
            let bracket_start = if is_image { i + 1 } else { i };
            let mut k = bracket_start + 1;
            let mut depth = 1usize;
            while k < len && depth > 0 {
                match bytes[k] {
                    b'\\' if k + 1 < len => k += 2,
                    b'[' => {
                        depth += 1;
                        k += 1;
                    }
                    b']' => {
                        depth -= 1;
                        k += 1;
                    }
                    _ => k += 1,
                }
            }
            if depth == 0 && k < len && bytes[k] == b'(' {
                let mut d = k + 1;
                while d < len && bytes[d].is_ascii_whitespace() {
                    d += 1;
                }
                if d < len && bytes[d] == b'<' {
                    let start = d;
                    d += 1;
                    while d < len && bytes[d] != b'>' && bytes[d] != b'\n' {
                        if bytes[d] == b'\\' && d + 1 < len {
                            d += 2;
                        } else {
                            d += 1;
                        }
                    }
                    if d < len && bytes[d] == b'>' {
                        let url = text[start + 1..d].trim().to_string();
                        let end = d + 1;
                        let mut close = end;
                        while close < len && bytes[close] != b')' && bytes[close] != b'\n' {
                            close += 1;
                        }
                        if close < len && bytes[close] == b')' {
                            out.push(MarkdownLinkTarget {
                                is_image,
                                dest_range: start..end,
                                url,
                            });
                            i = close + 1;
                            continue;
                        }
                    }
                } else if d < len && bytes[d] != b')' {
                    let start = d;
                    let mut paren_depth = 0usize;
                    while d < len {
                        match bytes[d] {
                            b'\\' if d + 1 < len => d += 2,
                            b'(' => {
                                paren_depth += 1;
                                d += 1;
                            }
                            b')' => {
                                if paren_depth == 0 {
                                    break;
                                }
                                paren_depth -= 1;
                                d += 1;
                            }
                            c if c.is_ascii_whitespace() => break,
                            _ => d += 1,
                        }
                    }
                    let end = d;
                    let mut close = end;
                    let mut quote: Option<u8> = None;
                    while close < len {
                        let c = bytes[close];
                        if let Some(q) = quote {
                            if c == b'\\' && close + 1 < len {
                                close += 2;
                                continue;
                            }
                            if c == q {
                                quote = None;
                            }
                            close += 1;
                        } else if c == b'"' || c == b'\'' {
                            quote = Some(c);
                            close += 1;
                        } else if c == b')' {
                            break;
                        } else if c == b'\n' {
                            break;
                        } else {
                            close += 1;
                        }
                    }
                    if close < len && bytes[close] == b')' && end > start {
                        out.push(MarkdownLinkTarget {
                            is_image,
                            dest_range: start..end,
                            url: text[start..end].to_string(),
                        });
                        i = close + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out
}

/// Extract unique Markdown image destination URLs (`![...](url)`) from `text`.
pub fn extract_markdown_image_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for target in scan_markdown_targets(text) {
        if target.is_image && !target.url.is_empty() && !urls.iter().any(|u| u == &target.url) {
            urls.push(target.url);
        }
    }
    urls
}

fn percent_decode_simple(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn target_matches_candidates(raw_url: &str, candidates: &[String]) -> bool {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return false;
    }
    if candidates.iter().any(|c| c == trimmed) {
        return true;
    }
    let decoded = percent_decode_simple(trimmed);
    if decoded != trimmed && candidates.iter().any(|c| c == &decoded) {
        return true;
    }
    let stripped = decoded.split(['?', '#']).next().unwrap_or("").trim();
    if !stripped.is_empty() && stripped != decoded && candidates.iter().any(|c| c == stripped) {
        return true;
    }
    false
}

/// Rewrite Markdown image/link targets matching any of `candidates` to `dest`,
/// without touching inline code spans or fenced code blocks.
pub fn rewrite_markdown_file_refs(text: &str, candidates: &[String], dest: &Path) -> (String, bool) {
    if candidates.is_empty() || !text.contains("](") {
        return (text.to_string(), false);
    }
    let targets = scan_markdown_targets(text);
    let formatted = format_markdown_dest(dest);
    let mut out = text.to_string();
    let mut replaced = false;
    for target in targets.into_iter().rev() {
        if target_matches_candidates(&target.url, candidates) {
            out.replace_range(target.dest_range, &formatted);
            replaced = true;
        }
    }
    (out, replaced)
}

/// Rewrite any Markdown image/link destination equal to `raw_url` to `dest`.
pub fn rewrite_markdown_exact_url(text: &str, raw_url: &str, dest: &Path) -> (String, bool) {
    if raw_url.is_empty() || !text.contains("](") {
        return (text.to_string(), false);
    }
    let targets = scan_markdown_targets(text);
    let formatted = format_markdown_dest(dest);
    let mut out = text.to_string();
    let mut replaced = false;
    for target in targets.into_iter().rev() {
        if target.url.trim() == raw_url.trim() {
            out.replace_range(target.dest_range, &formatted);
            replaced = true;
        }
    }
    (out, replaced)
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

    #[test]
    fn merges_multiple_sse_files_chunks_and_supports_delta_files() {
        let mut outcome = StreamOutcome::default();
        let mut events = Vec::new();
        let lines = [
            r#"data: {"choices":[{"delta":{"files":[{"name":"a.png","path":"a.png","content_type":"image/png","url":"/v1/files/a.png"}]}}]}"#,
            r#"data: {"choices":[{"delta":{}}],"files":[{"name":"b.jpg","path":"sub/b.jpg","content_type":"image/jpeg","url":"/v1/files/b.jpg"}]}"#,
            "data: [DONE]",
        ];
        for line in lines {
            let _ = process_sse_line(line, &mut outcome, &mut |ev| events.push(ev)).unwrap();
        }
        assert_eq!(outcome.files.len(), 2);
        assert_eq!(outcome.files[0].name, "a.png");
        assert_eq!(outcome.files[1].path, "sub/b.jpg");
    }

    #[test]
    fn decodes_data_urls_and_rewrites_markdown_refs_without_touching_inline_code() {
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nfake");
        let data_url = format!("data:image/png;base64,{png_b64}");
        let (mime, bytes) = decode_data_url(&data_url).unwrap();
        assert_eq!(mime, "image/png");
        assert!(bytes.starts_with(b"\x89PNG"));

        let file = ProducedFile {
            name: "idoubi.png".into(),
            path: "idoubi.png".into(),
            size: 123,
            content_type: "image/png".into(),
            url: "https://cloud.fastclaw.ai/v1/files/idoubi.png".into(),
            data_url: String::new(),
        };
        assert!(file.is_image());

        let md = "搞定 👇\n\n![idoubi.ai 截图](idoubi.png)\n\n已存到工作区 `idoubi.png`（约 670 KB）。\n```md\n![code](idoubi.png)\n```";
        let dest = Path::new("/tmp/threads/42/files/1_0_idoubi.png");
        let (rewritten, replaced) = rewrite_markdown_file_refs(md, &file.ref_candidates(), dest);
        assert!(replaced);
        assert!(rewritten.contains("![idoubi.ai 截图](/tmp/threads/42/files/1_0_idoubi.png)"));
        assert!(rewritten.contains("`idoubi.png`"));
        assert!(rewritten.contains("```md\n![code](idoubi.png)\n```"));

        let extracted = extract_markdown_image_urls(&format!(
            "Look: ![inline]({data_url}) and `![skip](data:image/png;base64,AAA=)`"
        ));
        assert_eq!(extracted, vec![data_url]);
    }

    #[tokio::test]
    async fn download_file_follows_same_origin_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("GET /v1/files/1 "));
            let resp = "HTTP/1.1 302 Found\r\nLocation: /v1/raw/1.png\r\nContent-Length: 0\r\n\r\n";
            sock.write_all(resp.as_bytes()).await.unwrap();
            drop(sock);

            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("GET /v1/raw/1.png "));
            let payload = b"PNGDATA";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\n\r\n",
                payload.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.write_all(payload).await.unwrap();
        });

        let client = Client::new(format!("http://{addr}"), "fc_test_key_12345".into()).unwrap();
        let bytes = client.download_file("/v1/files/1").await.unwrap();
        assert_eq!(bytes, b"PNGDATA");
        server.await.unwrap();
    }
}
