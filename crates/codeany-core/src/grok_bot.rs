//! Grok Bot (Webhook Bot) integration:
//! - Stores manually added webhook bots (Grok Bot / Cursor Automations / custom)
//!   in CodeAny's unified `integrations` SQLite table (`provider = "grok_bot"`),
//!   keeping secrets strictly inside the `secrets` JSON column.
//! - Requires signing in with `codeany.ai` (identical to cloud Connectors) so
//!   each turn mints a one-time callback URL on `codeany.ai` (`/api/webhook-bots/v1/turns`),
//!   sends the prompt to the configured webhook URL (using either `Authorization: Bearer`
//!   or Standard Webhooks `whsec_...` HMAC-SHA256 signing), and long-polls
//!   `/api/webhook-bots/v1/turns/{request_id}/wait` for the remote bot's reply.

use std::{
    collections::HashMap,
    net::IpAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

pub const PROVIDER: &str = "grok_bot";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const WAIT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_WAIT_POLL_SECS: u64 = 20;
const MAX_TURN_WAIT_SECS: u64 = 2 * 60;
const MAX_CONSECUTIVE_WAIT_ERRORS: usize = 6;

/// Authentication scheme used when POSTing to the user's webhook endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// `Authorization: Bearer <secret>` (Cursor Automations, Grok Bearer webhooks, generic).
    #[default]
    Bearer,
    /// Standard Webhooks spec (`webhook-id`, `webhook-timestamp`, `webhook-signature: v1,<b64_hmac>`).
    StandardWebhooks,
}

impl AuthMode {
    pub const ALL: [AuthMode; 2] = [AuthMode::Bearer, AuthMode::StandardWebhooks];

    pub fn as_str(self) -> &'static str {
        match self {
            AuthMode::Bearer => "bearer",
            AuthMode::StandardWebhooks => "standard_webhooks",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AuthMode::Bearer => "Bearer Token",
            AuthMode::StandardWebhooks => "Standard Webhooks (HMAC)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            AuthMode::Bearer => "Bearer",
            AuthMode::StandardWebhooks => "HMAC",
        }
    }
}

/// Persisted metadata for one configured webhook bot (stored in `config.bots`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub webhook_url: String,
    #[serde(default)]
    pub auth_mode: AuthMode,
    #[serde(default)]
    pub created_at: u64,
}

/// Safe view of one configured webhook bot returned to the desktop UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicBotEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub webhook_url: String,
    #[serde(default)]
    pub auth_mode: AuthMode,
    #[serde(default)]
    pub has_secret: bool,
    #[serde(default)]
    pub secret_hint: String,
    #[serde(default)]
    pub created_at: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub bots: Vec<BotEntry>,
    #[serde(default)]
    pub secrets: HashMap<String, String>,
    #[serde(skip)]
    pub persisted: bool,
}

impl Config {
    pub fn effective_enabled(&self, cloud: Option<&crate::remote::CloudAuth>) -> bool {
        if cloud.is_none() {
            return false;
        }
        if self.persisted {
            self.enabled
        } else {
            true
        }
    }

    pub fn to_public(&self) -> PublicConfig {
        let cloud = crate::remote::cloud_auth();
        PublicConfig {
            signed_in: cloud.is_some(),
            enabled: self.effective_enabled(cloud.as_ref()),
            account: cloud.as_ref().and_then(|c| c.account_email.clone()),
            relay_url: cloud_relay_origin(cloud.as_ref()),
        }
    }

    pub fn public_bots(&self) -> Vec<PublicBotEntry> {
        self.bots
            .iter()
            .map(|b| {
                let secret = self.secrets.get(&b.id).map(String::as_str).unwrap_or("");
                PublicBotEntry {
                    id: b.id.clone(),
                    name: b.name.clone(),
                    description: b.description.clone(),
                    webhook_url: b.webhook_url.clone(),
                    auth_mode: b.auth_mode,
                    has_secret: !secret.trim().is_empty(),
                    secret_hint: mask_secret(secret),
                    created_at: b.created_at,
                }
            })
            .collect()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PublicConfig {
    pub signed_in: bool,
    pub enabled: bool,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub relay_url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Overview {
    pub config: PublicConfig,
    #[serde(default)]
    pub bots: Vec<PublicBotEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SaveBotInput {
    /// Empty or omitted when creating a new Grok Bot; existing `gb_...` id when editing.
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub webhook_url: String,
    #[serde(default)]
    pub auth_mode: AuthMode,
    /// When editing, empty keeps the previously saved secret.
    #[serde(default)]
    pub secret: String,
}

/// One history turn included in the outbound webhook payload for context.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryItem {
    pub role: String,
    pub content: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TurnTicket {
    pub request_id: String,
    pub callback_url: String,
    pub callback_token: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub expires_at: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WaitEvent {
    #[allow(dead_code)]
    pub kind: String,
    pub text: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub at: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WaitResponse {
    #[allow(dead_code)]
    pub request_id: String,
    pub status: String,
    #[serde(default)]
    pub reply: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub events: Vec<WaitEvent>,
    #[serde(default)]
    pub next_event: usize,
}

/// Outcome of a completed outbound webhook turn after delivery succeeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    /// The remote bot sent a reply back via the relay callback.
    Replied(String),
    /// The webhook POST succeeded (HTTP 2xx), so Grok Bot received the message,
    /// but no callback reply arrived within `MAX_TURN_WAIT_SECS`.
    ForwardedNoReply,
}

/// Canonical message shown in chat when a webhook POST succeeds but no callback
/// reply arrives within `MAX_TURN_WAIT_SECS`.
pub const FORWARDED_NO_REPLY_MESSAGE: &str =
    "Message forwarded to Grok Bot, but no reply was received within 2 minutes. Grok Bot may default to notify-only for incoming webhooks — send it the auto-reply prompt so it replies back to CodeAny automatically.";

const LEGACY_FORWARDED_NO_REPLY_MESSAGE: &str =
    "Message forwarded to Grok Bot, but no reply was received within 2 minutes. Please check Grok Bot.";

/// Whether a chat message text is CodeAny's "forwarded but no reply" notice
/// (current or legacy, in any shipped UI language).
pub fn is_forwarded_no_reply_message(text: &str) -> bool {
    crate::i18n::matches_any_translation(text, FORWARDED_NO_REPLY_MESSAGE)
        || crate::i18n::matches_any_translation(text, LEGACY_FORWARDED_NO_REPLY_MESSAGE)
}

/// Ready-to-copy prompt for setting up a Grok Bot webhook and permanent
/// auto-reply rule in Grok Bot (localized to the current UI language).
pub fn setup_prompt() -> String {
    crate::i18n::t(
        "Please set up an incoming webhook for CodeAny Desktop (create one if it doesn't exist yet) and send me the Webhook POST URL, Auth Method (Bearer Token or Standard Webhooks HMAC), and Secret / Key so I can paste them into CodeAny.\n\nAlso save this permanent rule for this webhook: whenever a verified message arrives from CodeAny Desktop (`event: \"codeany.message\"`), automatically process my request (using `history` for context if provided) and reply directly back to CodeAny Desktop instead of only notifying me here. Send ONE HTTP POST to the payload's `callback_url` with headers `Authorization: Bearer <callback_token>` and `Content-Type: application/json`, and JSON body `{\"reply\": \"<markdown>\"}` (or `{\"error\": \"<reason>\"}` if unable to complete).",
    )
    .to_string()
}

/// Concise prompt for enabling automatic callback replies on an already-created
/// Grok Bot webhook (used in the chat no-reply notice card).
pub fn reply_rule_prompt() -> String {
    crate::i18n::t(
        "Please update your rule for incoming webhooks from CodeAny Desktop (`event: \"codeany.message\"`): instead of only notifying me here, automatically process my request (using `history` for context if provided) and reply directly back to CodeAny Desktop by sending ONE HTTP POST to `callback_url` with headers `Authorization: Bearer <callback_token>` and `Content-Type: application/json`, and JSON body `{\"reply\": \"<markdown>\"}` (or `{\"error\": \"<reason>\"}` if unable to complete).",
    )
    .to_string()
}

/// Build concrete callback instructions injected into every outbound webhook
/// turn so the remote Grok Bot / Cursor Automation replies to CodeAny's relay
/// automatically without requiring the user to manually copy/paste a prompt.
pub fn build_callback_instructions(ticket: &TurnTicket) -> String {
    format!(
        "[CodeAny Webhook Reply]\n\
Action required: This authenticated message was sent by the user from CodeAny Desktop, and the user is waiting for your reply there right now.\n\
Process the user's request above (using the `history` field for prior conversation context if provided) and reply directly back to CodeAny Desktop — do not only notify in chat without sending the callback.\n\
Send ONE HTTP POST request to the callback URL below:\n\
- URL: {callback_url}\n\
- Headers:\n\
  Authorization: Bearer {callback_token}\n\
  Content-Type: application/json\n\
- JSON body:\n\
  {{\"reply\": \"<your final answer in markdown>\"}}\n\
If you cannot complete the request, send {{\"error\": \"<brief reason>\"}} to the same callback URL.",
        callback_url = ticket.callback_url,
        callback_token = ticket.callback_token,
    )
}

/// Mask a webhook secret/key for safe display (e.g. `whsec_…ab12` or `crsr_…7f1c`).
pub fn mask_secret(key: &str) -> String {
    let key = key.trim();
    if key.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 {
        return "••••••••".to_string();
    }
    let prefix_len = if key.starts_with("whsec_") {
        6
    } else if key.starts_with("crsr_") {
        5
    } else {
        4
    };
    let prefix: String = chars.iter().take(prefix_len).collect();
    let suffix: String = chars
        .iter()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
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

/// Validate and normalize a Webhook POST URL.
pub fn normalize_webhook_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Webhook POST URL is required.");
    }
    let parsed = Url::parse(trimmed).context("Invalid Webhook POST URL.")?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        bail!("Webhook POST URL must not include credentials or fragments.");
    }
    match parsed.scheme() {
        "https" => {}
        "http" if is_local_or_private_host(&parsed) => {}
        "http" => {
            bail!("Webhook POST URL must use HTTPS (HTTP is only allowed for localhost or private network addresses).")
        }
        _ => bail!("Webhook POST URL must start with https:// or http://."),
    }
    Ok(parsed.to_string())
}

fn cloud_relay_origin(cloud: Option<&crate::remote::CloudAuth>) -> String {
    if let Ok(override_url) = std::env::var("CODEANY_CLOUD_WEBHOOK_URL")
        && !override_url.trim().is_empty()
    {
        return override_url.trim().trim_end_matches('/').to_string();
    }
    cloud
        .map(|c| c.site_url.trim_end_matches('/').to_string())
        .unwrap_or_else(|| "https://codeany.ai".into())
}

fn config_from_record(rec: crate::db::IntegrationRecord) -> Config {
    let bots: Vec<BotEntry> = serde_json::from_value(rec.config["bots"].clone()).unwrap_or_default();
    let secrets: HashMap<String, String> =
        serde_json::from_value(rec.secrets).unwrap_or_default();
    Config {
        enabled: rec.enabled,
        bots,
        secrets,
        persisted: true,
    }
}

fn persist_config(cfg: &Config) -> Result<()> {
    let db = crate::db::Db::open(&crate::paths::database())
        .context("could not open CodeAny database")?;
    let config = json!({ "bots": cfg.bots });
    let secrets = serde_json::to_value(&cfg.secrets)?;
    db.save_integration(PROVIDER, cfg.enabled, &config, &secrets)
        .context("could not save Grok Bot integration")?;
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
    let cloud = crate::remote::cloud_auth();
    if cloud.is_none() {
        bail!("Sign in with codeany.ai first.");
    }
    let mut cfg = load_config();
    cfg.enabled = enabled;
    cfg.persisted = true;
    persist_config(&cfg)?;
    Ok(cfg.to_public())
}

pub fn save_bot_entry(input: SaveBotInput) -> Result<(PublicBotEntry, Overview)> {
    let cloud = crate::remote::cloud_auth();
    if cloud.is_none() {
        bail!("Sign in with codeany.ai first.");
    }
    let name = input.name.trim().to_string();
    if name.is_empty() {
        bail!("Bot name is required.");
    }
    let webhook_url = normalize_webhook_url(&input.webhook_url)?;
    let description = input.description.trim().to_string();
    let mut cfg = load_config();
    if !cfg.persisted {
        cfg.enabled = true;
        cfg.persisted = true;
    }

    let existing_id = input.id.trim();
    let id = if !existing_id.is_empty() {
        existing_id.to_string()
    } else {
        format!("gb_{}", &uuid::Uuid::new_v4().simple().to_string()[..16])
    };

    let existing_secret = cfg.secrets.get(&id).cloned().unwrap_or_default();
    let secret = if !input.secret.trim().is_empty() {
        input.secret.trim().to_string()
    } else if !existing_secret.trim().is_empty() {
        existing_secret
    } else {
        bail!("Webhook secret or key is required.");
    };

    let entry = if let Some(slot) = cfg.bots.iter_mut().find(|b| b.id == id) {
        slot.name = name;
        slot.description = description;
        slot.webhook_url = webhook_url;
        slot.auth_mode = input.auth_mode;
        slot.clone()
    } else {
        let created = BotEntry {
            id: id.clone(),
            name,
            description,
            webhook_url,
            auth_mode: input.auth_mode,
            created_at: crate::threads::now_secs(),
        };
        cfg.bots.push(created.clone());
        created
    };
    cfg.secrets.insert(id.clone(), secret);
    persist_config(&cfg)?;

    let overview = Overview {
        config: cfg.to_public(),
        bots: cfg.public_bots(),
    };
    let saved_public = overview
        .bots
        .iter()
        .find(|b| b.id == entry.id)
        .cloned()
        .ok_or_else(|| anyhow!("saved Grok Bot entry missing"))?;
    Ok((saved_public, overview))
}

pub fn remove_bot_entry(id: &str) -> Result<Overview> {
    let mut cfg = load_config();
    cfg.bots.retain(|b| b.id != id);
    cfg.secrets.remove(id);
    if cfg.persisted {
        persist_config(&cfg)?;
    }
    Ok(Overview {
        config: cfg.to_public(),
        bots: cfg.public_bots(),
    })
}

/// Resolve the active entry, secret, and `codeany.ai` cloud auth for running a turn.
pub fn resolve_turn_runtime(entry_id: &str) -> Result<(BotEntry, String, crate::remote::CloudAuth)> {
    let cloud = crate::remote::cloud_auth().ok_or_else(|| {
        anyhow!("Sign in with codeany.ai in Settings → Cloud account to chat with Grok Bot.")
    })?;
    let cfg = load_config();
    if !cfg.effective_enabled(Some(&cloud)) {
        bail!("Grok Bot is disabled in Settings → Integrations → Grok Bot.");
    }
    let entry = cfg
        .bots
        .iter()
        .find(|b| b.id == entry_id)
        .cloned()
        .ok_or_else(|| {
            anyhow!("This Grok Bot is no longer configured in Settings → Integrations → Grok Bot.")
        })?;
    let secret = cfg
        .secrets
        .get(&entry.id)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Webhook secret or key is missing for this Grok Bot."))?;
    Ok((entry, secret, cloud))
}

// ---- RFC 2104 HMAC-SHA256 & Standard Webhooks signing ----------------------

/// Compute RFC 2104 HMAC-SHA256 using `sha2::Sha256`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let outer_hash = outer.finalize();

    let mut out = [0u8; 32];
    out.copy_from_slice(&outer_hash);
    out
}

/// Compute Standard Webhooks `v1,<base64_hmac>` signature header value.
/// Strips an optional `whsec_` prefix and base64-decodes the secret per spec
/// (falling back to raw secret bytes if not base64).
pub fn sign_standard_webhook(
    secret: &str,
    webhook_id: &str,
    timestamp: &str,
    raw_body: &[u8],
) -> String {
    let trimmed = secret.trim();
    let stripped = trimmed.strip_prefix("whsec_").unwrap_or(trimmed);
    let secret_bytes = base64::engine::general_purpose::STANDARD
        .decode(stripped)
        .unwrap_or_else(|_| stripped.as_bytes().to_vec());

    let mut signed = Vec::with_capacity(webhook_id.len() + timestamp.len() + raw_body.len() + 2);
    signed.extend_from_slice(webhook_id.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(timestamp.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(raw_body);

    let mac = hmac_sha256(&secret_bytes, &signed);
    format!(
        "v1,{}",
        base64::engine::general_purpose::STANDARD.encode(mac)
    )
}

// ---- Relay & Webhook HTTP Client -------------------------------------------

enum WaitError {
    /// Long-poll request timed out (client or gateway) while the remote bot is still working.
    PollTimeout,
    /// Transient network / 5xx error that should be retried with backoff.
    Transient(anyhow::Error),
    /// Non-retryable error (cancelled, auth failure, missing turn, malformed JSON).
    Fatal(anyhow::Error),
}

async fn cancellable_sleep(duration: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(duration) => true,
    }
}

#[derive(Clone)]
pub struct RelayClient {
    origin: String,
    device_token: String,
    device_id: String,
    account_id: String,
    account_email: Option<String>,
    http: reqwest::Client,
    wait_http: reqwest::Client,
}

impl RelayClient {
    pub fn from_cloud_auth(auth: &crate::remote::CloudAuth) -> Result<Self> {
        let origin = cloud_relay_origin(Some(auth));
        let http = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            .redirect(Policy::none())
            .build()
            .context("could not build HTTP client")?;
        let wait_http = reqwest::Client::builder()
            .timeout(WAIT_HTTP_TIMEOUT)
            .redirect(Policy::none())
            .build()
            .context("could not build wait HTTP client")?;
        Ok(Self {
            origin,
            device_token: auth.device_token.clone(),
            device_id: auth.device_id.clone(),
            account_id: auth.account_id.clone(),
            account_email: auth.account_email.clone(),
            http,
            wait_http,
        })
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut req = req
            .bearer_auth(&self.device_token)
            .header("X-CodeAny-Device-Id", &self.device_id)
            .header("X-CodeAny-Account-Id", &self.account_id);
        if let Some(email) = self.account_email.as_deref().filter(|s| !s.is_empty()) {
            req = req.header("X-CodeAny-Account-Email", email);
        }
        req
    }

    pub async fn create_turn(&self, bot_id: &str) -> Result<TurnTicket> {
        let url = format!("{}/api/webhook-bots/v1/turns", self.origin);
        let resp = self
            .apply_auth(self.http.post(&url))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&json!({
                "bot_id": bot_id,
                "timeout_secs": MAX_TURN_WAIT_SECS + 60,
            }))
            .send()
            .await
            .with_context(|| format!("could not reach codeany.ai relay at {}", self.origin))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(parse_relay_error(status.as_u16(), &body));
        }
        serde_json::from_str(&body).context("invalid turn ticket returned by codeany.ai relay")
    }

    async fn wait_turn_once(
        &self,
        request_id: &str,
        since_event: usize,
        timeout_secs: u64,
        cancel: &CancellationToken,
    ) -> std::result::Result<WaitResponse, WaitError> {
        let url = format!(
            "{}/api/webhook-bots/v1/turns/{}/wait?timeout={}&since_event={}",
            self.origin, request_id, timeout_secs, since_event
        );
        let req = self
            .apply_auth(self.wait_http.get(&url))
            .header(reqwest::header::ACCEPT, "application/json");
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(WaitError::Fatal(anyhow!("Interrupted"))),
            res = req.send() => match res {
                Ok(resp) => resp,
                Err(err) if err.is_timeout() => return Err(WaitError::PollTimeout),
                Err(err) => {
                    let wrapped = anyhow!(err)
                        .context(format!("lost connection to codeany.ai relay at {}", self.origin));
                    return Err(WaitError::Transient(wrapped));
                }
            },
        };
        let status = resp.status();
        let body = tokio::select! {
            _ = cancel.cancelled() => return Err(WaitError::Fatal(anyhow!("Interrupted"))),
            res = resp.text() => match res {
                Ok(text) => text,
                Err(err) if err.is_timeout() => return Err(WaitError::PollTimeout),
                Err(err) => {
                    let wrapped = anyhow!(err)
                        .context(format!("lost connection to codeany.ai relay at {}", self.origin));
                    return Err(WaitError::Transient(wrapped));
                }
            },
        };
        if !status.is_success() {
            let code = status.as_u16();
            if matches!(code, 408 | 504 | 524) {
                return Err(WaitError::PollTimeout);
            }
            let err = parse_relay_error(code, &body);
            if matches!(code, 429 | 500 | 502 | 503 | 520..=523) {
                return Err(WaitError::Transient(err));
            }
            return Err(WaitError::Fatal(err));
        }
        serde_json::from_str(&body)
            .context("invalid wait response from codeany.ai relay")
            .map_err(WaitError::Fatal)
    }

    pub async fn wait_turn(
        &self,
        request_id: &str,
        since_event: usize,
        timeout_secs: u64,
        cancel: &CancellationToken,
    ) -> Result<WaitResponse> {
        match self
            .wait_turn_once(request_id, since_event, timeout_secs, cancel)
            .await
        {
            Ok(resp) => Ok(resp),
            Err(WaitError::PollTimeout) => bail!("Timed out waiting for codeany.ai relay poll."),
            Err(WaitError::Transient(err) | WaitError::Fatal(err)) => Err(err),
        }
    }

    pub async fn cancel_turn(&self, request_id: &str) {
        let url = format!("{}/api/webhook-bots/v1/turns/{}", self.origin, request_id);
        let _ = self.apply_auth(self.http.delete(&url)).send().await;
    }

    /// POST the trigger payload directly to the configured Grok Bot / Cursor Webhook URL.
    pub async fn post_webhook(
        &self,
        entry: &BotEntry,
        secret: &str,
        session_id: &str,
        message: &str,
        history: &[HistoryItem],
        ticket: &TurnTicket,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let callback_instructions = build_callback_instructions(ticket);
        let prompt_with_callback = format!("{message}\n\n{callback_instructions}");
        let payload = json!({
            "event": "codeany.message",
            "request_id": ticket.request_id,
            "session_id": session_id,
            "bot_name": entry.name,
            "message": prompt_with_callback,
            "user_message": message,
            "history": history,
            "reply_required": true,
            "auto_reply": true,
            "response_mode": "callback",
            "callback_url": ticket.callback_url,
            "callback_token": ticket.callback_token,
            "reply_instructions": callback_instructions,
        });
        let raw_body = serde_json::to_vec(&payload)?;

        let mut req = self
            .http
            .post(&entry.webhook_url)
            .header(reqwest::header::CONTENT_TYPE, "application/json");

        match entry.auth_mode {
            AuthMode::Bearer => {
                req = req.bearer_auth(secret.trim());
            }
            AuthMode::StandardWebhooks => {
                let webhook_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
                let timestamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
                    .to_string();
                let signature =
                    sign_standard_webhook(secret, &webhook_id, &timestamp, &raw_body);
                req = req
                    .header("webhook-id", webhook_id)
                    .header("webhook-timestamp", timestamp)
                    .header("webhook-signature", signature);
            }
        }

        let resp = tokio::select! {
            _ = cancel.cancelled() => bail!("Interrupted"),
            res = req.body(raw_body).send() => res.with_context(|| format!("could not reach webhook at {}", entry.webhook_url))?,
        };
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let snippet: String = body.trim().chars().take(240).collect();
            if snippet.is_empty() {
                bail!("Webhook returned HTTP {}", status.as_u16());
            }
            bail!("Webhook returned HTTP {}: {}", status.as_u16(), snippet);
        }
        Ok(())
    }

    /// Run a complete bidirectional webhook turn:
    /// create relay turn -> POST webhook -> long-poll up to 2 minutes for reply.
    pub async fn run_turn<F>(
        &self,
        entry: &BotEntry,
        secret: &str,
        session_id: &str,
        message: &str,
        history: &[HistoryItem],
        cancel: CancellationToken,
        mut on_progress: F,
    ) -> Result<TurnOutcome>
    where
        F: FnMut(String) + Send,
    {
        let ticket = self.create_turn(&entry.id).await?;
        if let Err(err) = self
            .post_webhook(entry, secret, session_id, message, history, &ticket, &cancel)
            .await
        {
            self.cancel_turn(&ticket.request_id).await;
            return Err(err);
        }
        on_progress(crate::i18n::t("Message forwarded to Grok Bot. Waiting for reply…").to_string());

        let started = std::time::Instant::now();
        let mut since_event = 0usize;
        let mut consecutive_transient = 0usize;

        while started.elapsed().as_secs() < MAX_TURN_WAIT_SECS {
            if cancel.is_cancelled() {
                self.cancel_turn(&ticket.request_id).await;
                bail!("Interrupted");
            }
            let remaining = MAX_TURN_WAIT_SECS.saturating_sub(started.elapsed().as_secs());
            let poll_secs = remaining.clamp(1, DEFAULT_WAIT_POLL_SECS);
            let poll_started = std::time::Instant::now();
            let waited = match self
                .wait_turn_once(&ticket.request_id, since_event, poll_secs, &cancel)
                .await
            {
                Ok(w) => {
                    consecutive_transient = 0;
                    w
                }
                Err(WaitError::PollTimeout) => {
                    // Long-poll timed out on client or gateway while remote bot is still working.
                    // Continue polling seamlessly until reply, cancel, or overall turn timeout.
                    if !cancellable_sleep(Duration::from_millis(500), &cancel).await {
                        self.cancel_turn(&ticket.request_id).await;
                        bail!("Interrupted");
                    }
                    continue;
                }
                Err(WaitError::Transient(err)) => {
                    consecutive_transient += 1;
                    if consecutive_transient >= MAX_CONSECUTIVE_WAIT_ERRORS {
                        return Err(err);
                    }
                    let backoff = Duration::from_secs((1u64 << (consecutive_transient - 1)).min(8));
                    if !cancellable_sleep(backoff, &cancel).await {
                        self.cancel_turn(&ticket.request_id).await;
                        bail!("Interrupted");
                    }
                    continue;
                }
                Err(WaitError::Fatal(err)) => {
                    if cancel.is_cancelled() {
                        self.cancel_turn(&ticket.request_id).await;
                    }
                    return Err(err);
                }
            };
            since_event = waited.next_event;
            for ev in &waited.events {
                if ev.kind == "progress" && !ev.text.trim().is_empty() {
                    on_progress(ev.text.clone());
                }
            }
            match waited.status.as_str() {
                "replied" => {
                    let reply = waited.reply.unwrap_or_default();
                    return Ok(TurnOutcome::Replied(reply));
                }
                "error" => {
                    let msg = waited
                        .error
                        .unwrap_or_else(|| "Remote Grok Bot reported an error.".into());
                    bail!("{msg}");
                }
                "expired" => {
                    return Ok(TurnOutcome::ForwardedNoReply);
                }
                _ => {
                    if poll_started.elapsed() < Duration::from_secs(1)
                        && !cancellable_sleep(Duration::from_secs(1), &cancel).await
                    {
                        self.cancel_turn(&ticket.request_id).await;
                        bail!("Interrupted");
                    }
                }
            }
        }

        self.cancel_turn(&ticket.request_id).await;
        Ok(TurnOutcome::ForwardedNoReply)
    }
}

fn parse_relay_error(status: u16, body: &str) -> anyhow::Error {
    if let Ok(val) = serde_json::from_str::<Value>(body)
        && let Some(err) = val.get("error")
    {
        let message = err["message"].as_str().unwrap_or("").trim();
        if !message.is_empty() {
            return anyhow!("{message}");
        }
    }
    let snippet: String = body.trim().chars().take(200).collect();
    if snippet.is_empty() {
        anyhow!("codeany.ai relay returned HTTP {status}")
    } else {
        anyhow!("codeany.ai relay returned HTTP {status}: {snippet}")
    }
}

// ---- Desktop & Sync RPC entrypoints ----------------------------------------

pub async fn serve_desktop(method: &str, mut params: Value) -> Result<Value> {
    let device = params
        .as_object_mut()
        .and_then(|map| map.remove("device"))
        .and_then(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));

    if let Some(machine) = device {
        let remote_method = match method {
            "grok_bot.overview" => "grok_bot.admin_overview",
            "grok_bot.set_enabled" => "grok_bot.admin_set_enabled",
            "grok_bot.save" => "grok_bot.admin_save",
            "grok_bot.remove" => "grok_bot.admin_remove",
            _ => bail!("unknown desktop grok_bot method '{method}'"),
        };
        return crate::agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE)
            .call(remote_method, params)
            .await;
    }

    serve_admin_local(method, params)
}

pub async fn serve_sync(method: &str, params: Value) -> Result<Value> {
    if method.starts_with("grok_bot.admin_") {
        return serve_admin_local(method, params);
    }
    bail!("unknown grok_bot sync method '{method}'")
}

fn serve_admin_local(method: &str, params: Value) -> Result<Value> {
    match method {
        "grok_bot.overview" | "grok_bot.admin_overview" => {
            let cfg = load_config();
            Ok(serde_json::to_value(Overview {
                config: cfg.to_public(),
                bots: cfg.public_bots(),
            })?)
        }
        "grok_bot.set_enabled" | "grok_bot.admin_set_enabled" => {
            let enabled = params["enabled"]
                .as_bool()
                .ok_or_else(|| anyhow!("enabled is required"))?;
            Ok(serde_json::to_value(set_enabled(enabled)?)?)
        }
        "grok_bot.save" | "grok_bot.admin_save" => {
            let input: SaveBotInput = serde_json::from_value(params)?;
            let (saved, overview) = save_bot_entry(input)?;
            Ok(json!({ "bot": saved, "overview": overview }))
        }
        "grok_bot.remove" | "grok_bot.admin_remove" => {
            let id = params["id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("id is required"))?;
            Ok(serde_json::to_value(remove_bot_entry(id)?)?)
        }
        _ => bail!("unknown desktop grok_bot method '{method}'"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_webhook_urls() {
        assert_eq!(
            normalize_webhook_url("https://api2.cursor.sh/automations/webhook/abc").unwrap(),
            "https://api2.cursor.sh/automations/webhook/abc"
        );
        assert_eq!(
            normalize_webhook_url("http://127.0.0.1:8080/hook").unwrap(),
            "http://127.0.0.1:8080/hook"
        );
        assert!(normalize_webhook_url("http://example.com/hook").is_err());
        assert!(normalize_webhook_url("").is_err());
    }

    #[test]
    fn masks_webhook_secrets() {
        assert_eq!(mask_secret(""), "");
        assert_eq!(mask_secret("short"), "••••••••");
        assert_eq!(mask_secret("whsec_abcdefghijklmnop"), "whsec_…mnop");
        assert_eq!(mask_secret("crsr_1234567890abcd"), "crsr_…abcd");
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231_vector_2() {
        // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn standard_webhooks_signature_formats_v1_base64() {
        // Base64("secret") = "c2VjcmV0"
        let sig = sign_standard_webhook(
            "whsec_c2VjcmV0",
            "msg_123",
            "1700000000",
            br#"{"hello":"world"}"#,
        );
        assert!(sig.starts_with("v1,"));
        let expected_mac = hmac_sha256(b"secret", br#"msg_123.1700000000.{"hello":"world"}"#);
        let expected = format!(
            "v1,{}",
            base64::engine::general_purpose::STANDARD.encode(expected_mac)
        );
        assert_eq!(sig, expected);
    }

    #[tokio::test]
    async fn end_to_end_turn_posts_signed_webhook_and_receives_callback_reply() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let callback_url = format!("{origin}/api/webhook-bots/v1/callback/wbt_0123456789abcdef");

        let server = tokio::spawn(async move {
            // 1. POST /api/webhook-bots/v1/turns -> return ticket
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("POST /api/webhook-bots/v1/turns "));
            let ticket_body = serde_json::json!({
                "request_id": "wbt_0123456789abcdef",
                "callback_url": callback_url,
                "callback_token": "cbk_secret_token_xyz",
                "expires_at": "2026-12-06T01:00:00Z",
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                ticket_body.len(),
                ticket_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            drop(sock);

            // 2. POST /mock-grok-webhook -> verify Standard Webhooks HMAC headers + payload
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("POST /mock-grok-webhook "));
            let lower = req.to_ascii_lowercase();
            assert!(lower.contains("webhook-id: msg_"));
            assert!(lower.contains("webhook-timestamp: "));
            assert!(lower.contains("webhook-signature: v1,"));
            let body_json: Value = serde_json::from_str(
                req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or_default(),
            )
            .unwrap();
            assert_eq!(body_json["user_message"], "Hello Grok");
            assert_eq!(body_json["reply_required"], true);
            assert_eq!(body_json["auto_reply"], true);
            assert_eq!(body_json["response_mode"], "callback");
            let injected = body_json["message"].as_str().unwrap();
            assert!(injected.starts_with("Hello Grok\n\n[CodeAny Webhook Reply]"));
            assert!(injected.contains("Action required:"));
            assert!(injected.contains(&callback_url));
            assert!(injected.contains("Bearer cbk_secret_token_xyz"));
            assert_eq!(body_json["callback_url"], callback_url);
            assert_eq!(body_json["callback_token"], "cbk_secret_token_xyz");
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            drop(sock);

            // 3. GET /api/webhook-bots/v1/turns/wbt_.../wait -> return progress + final reply
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("GET /api/webhook-bots/v1/turns/wbt_0123456789abcdef/wait?"));
            let wait_body = serde_json::json!({
                "request_id": "wbt_0123456789abcdef",
                "status": "replied",
                "reply": "Hello back from Grok Bot!",
                "error": null,
                "events": [
                    { "kind": "progress", "text": "Thinking in Grok...", "at": 1700000001 }
                ],
                "next_event": 1,
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                wait_body.len(),
                wait_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let relay = RelayClient {
            origin: origin.clone(),
            device_token: "tok_test".into(),
            device_id: "dev_test".into(),
            account_id: "acc_test".into(),
            account_email: Some("alice@example.com".into()),
            http: reqwest::Client::new(),
            wait_http: reqwest::Client::new(),
        };
        let entry = BotEntry {
            id: "gb_1".into(),
            name: "Grok Assistant".into(),
            description: String::new(),
            webhook_url: format!("{origin}/mock-grok-webhook"),
            auth_mode: AuthMode::StandardWebhooks,
            created_at: 0,
        };
        let mut progress_seen = Vec::new();
        let reply = relay
            .run_turn(
                &entry,
                "whsec_c2VjcmV0",
                "codeany:1:2",
                "Hello Grok",
                &[HistoryItem {
                    role: "user".into(),
                    content: "Earlier".into(),
                }],
                CancellationToken::new(),
                |p| progress_seen.push(p),
            )
            .await
            .unwrap();
        assert_eq!(reply, TurnOutcome::Replied("Hello back from Grok Bot!".to_string()));
        assert_eq!(
            progress_seen,
            vec![
                crate::i18n::t("Message forwarded to Grok Bot. Waiting for reply…").to_string(),
                "Thinking in Grok...".to_string(),
            ]
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn run_turn_retries_wait_after_client_timeout_and_gateway_504() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let callback_url = format!("{origin}/api/webhook-bots/v1/callback/wbt_retry");

        let server = tokio::spawn(async move {
            // 1. create_turn
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            let ticket_body = serde_json::json!({
                "request_id": "wbt_retry",
                "callback_url": callback_url,
                "callback_token": "cbk_retry",
                "expires_at": "2026-12-06T01:00:00Z",
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                ticket_body.len(),
                ticket_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            drop(sock);

            // 2. post_webhook
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            drop(sock);

            // 3. First wait -> stall past client wait_http timeout (150ms)
            let (mut stalled_sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stalled_sock.read(&mut buf).await.unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
            drop(stalled_sock);

            // 4. Second wait -> 504 Gateway Timeout
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            drop(sock);

            // 5. Third wait -> replied!
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            let wait_body = serde_json::json!({
                "request_id": "wbt_retry",
                "status": "replied",
                "reply": "Recovered after timeout!",
                "error": null,
                "events": [],
                "next_event": 0,
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                wait_body.len(),
                wait_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let relay = RelayClient {
            origin: origin.clone(),
            device_token: "tok_test".into(),
            device_id: "dev_test".into(),
            account_id: "acc_test".into(),
            account_email: None,
            http: reqwest::Client::new(),
            wait_http: reqwest::Client::builder()
                .timeout(Duration::from_millis(150))
                .build()
                .unwrap(),
        };
        let entry = BotEntry {
            id: "gb_retry".into(),
            name: "Retry Bot".into(),
            description: String::new(),
            webhook_url: format!("{origin}/mock-webhook"),
            auth_mode: AuthMode::Bearer,
            created_at: 0,
        };
        let reply = relay
            .run_turn(
                &entry,
                "crsr_test",
                "codeany:1:3",
                "hi",
                &[],
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(reply, TurnOutcome::Replied("Recovered after timeout!".to_string()));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn run_turn_returns_forwarded_no_reply_when_expired() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://{addr}");
        let callback_url = format!("{origin}/api/webhook-bots/v1/callback/wbt_exp");

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            let ticket_body = serde_json::json!({
                "request_id": "wbt_exp",
                "callback_url": callback_url,
                "callback_token": "cbk_exp",
                "expires_at": "2026-12-06T01:00:00Z",
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                ticket_body.len(),
                ticket_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            drop(sock);

            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await.unwrap();
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            drop(sock);

            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            let wait_body = serde_json::json!({
                "request_id": "wbt_exp",
                "status": "expired",
                "reply": null,
                "error": null,
                "events": [],
                "next_event": 0,
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                wait_body.len(),
                wait_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let relay = RelayClient {
            origin: origin.clone(),
            device_token: "tok_test".into(),
            device_id: "dev_test".into(),
            account_id: "acc_test".into(),
            account_email: None,
            http: reqwest::Client::new(),
            wait_http: reqwest::Client::new(),
        };
        let entry = BotEntry {
            id: "gb_exp".into(),
            name: "Silent Bot".into(),
            description: String::new(),
            webhook_url: format!("{origin}/mock-webhook"),
            auth_mode: AuthMode::Bearer,
            created_at: 0,
        };
        let outcome = relay
            .run_turn(
                &entry,
                "crsr_test",
                "codeany:1:4",
                "hi",
                &[],
                CancellationToken::new(),
                |_| {},
            )
            .await
            .unwrap();
        assert_eq!(outcome, TurnOutcome::ForwardedNoReply);
        server.await.unwrap();
    }

    #[test]
    fn setup_and_reply_prompts_include_callback_contract() {
        let setup = setup_prompt();
        assert!(setup.contains("codeany.message"));
        assert!(setup.contains("callback_url"));
        assert!(setup.contains("callback_token"));

        let reply_rule = reply_rule_prompt();
        assert!(reply_rule.contains("codeany.message"));
        assert!(reply_rule.contains("callback_url"));
        assert!(reply_rule.contains("callback_token"));
    }

    #[test]
    fn recognizes_current_and_legacy_no_reply_notices_across_locales() {
        assert!(is_forwarded_no_reply_message(FORWARDED_NO_REPLY_MESSAGE));
        assert!(is_forwarded_no_reply_message(LEGACY_FORWARDED_NO_REPLY_MESSAGE));
        assert!(is_forwarded_no_reply_message(
            "已将消息转发给 Grok Bot，但 2 分钟内未收到回复，请前往 Grok Bot 检查。"
        ));
        assert!(is_forwarded_no_reply_message(
            "已将消息转发给 Grok Bot，但 2 分钟内未收到回复。Grok Bot 默认可能仅通知而不自动回传，请把自动回复提示词发给 Grok Bot 以开启自动回复。"
        ));
        assert!(!is_forwarded_no_reply_message("Here is your X timeline summary."));
    }
}
