//! Unified automation policy, per-site / per-app allowlists, interactive
//! desktop approval bridge, and CLI screenshot materialization for Browser Use
//! and Computer Use.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;

fn default_headless_browser() -> bool {
    crate::is_server_mode() || cfg!(target_os = "linux")
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Policy {
    #[serde(default)]
    pub computer_use_enabled: bool,
    #[serde(default)]
    pub browser_use_enabled: bool,
    #[serde(default = "default_headless_browser")]
    pub headless_browser_enabled: bool,
    #[serde(default)]
    pub browser_auto_allow_sites: bool,
    #[serde(default)]
    pub computer_auto_allow_apps: bool,
    #[serde(default)]
    pub allowed_sites: Vec<String>,
    #[serde(default)]
    pub blocked_sites: Vec<String>,
    #[serde(default)]
    pub allowed_apps: Vec<String>,
    #[serde(default)]
    pub blocked_apps: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            computer_use_enabled: false,
            browser_use_enabled: false,
            headless_browser_enabled: default_headless_browser(),
            browser_auto_allow_sites: false,
            computer_auto_allow_apps: false,
            allowed_sites: Vec::new(),
            blocked_sites: Vec::new(),
            allowed_apps: Vec::new(),
            blocked_apps: Vec::new(),
        }
    }
}

static SESSION_SITES: OnceLock<Mutex<HashMap<String, HashSet<String>>>> = OnceLock::new();
static SESSION_APPS: OnceLock<Mutex<HashMap<String, HashSet<String>>>> = OnceLock::new();
static LAST_SHOT_PRUNE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
const SHOT_PRUNE_INTERVAL: Duration = Duration::from_secs(10 * 60);

fn session_sites() -> &'static Mutex<HashMap<String, HashSet<String>>> {
    SESSION_SITES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn session_apps() -> &'static Mutex<HashMap<String, HashSet<String>>> {
    SESSION_APPS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn policy_path() -> PathBuf {
    crate::paths::home().join("automation.json")
}

pub fn policy() -> Policy {
    let path = policy_path();
    let Ok(bytes) = std::fs::read(&path) else {
        return Policy::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn save_policy(mut p: Policy) -> Result<Policy> {
    p.allowed_sites = dedup_normalized_origins(p.allowed_sites);
    p.blocked_sites = dedup_normalized_origins(p.blocked_sites);
    p.allowed_apps = dedup_strings(p.allowed_apps);
    p.blocked_apps = dedup_strings(p.blocked_apps);
    let bytes = serde_json::to_vec_pretty(&p)?;
    agl::config::write_private(&policy_path(), &bytes)?;
    Ok(p)
}

pub fn update_policy(patch: &Value) -> Result<Policy> {
    let mut p = policy();
    if let Some(v) = patch["computer_use_enabled"].as_bool() {
        p.computer_use_enabled = v;
    }
    if let Some(v) = patch["browser_use_enabled"].as_bool() {
        p.browser_use_enabled = v;
    }
    if let Some(v) = patch["headless_browser_enabled"].as_bool() {
        p.headless_browser_enabled = v;
    }
    if let Some(v) = patch["browser_auto_allow_sites"].as_bool() {
        p.browser_auto_allow_sites = v;
    }
    if let Some(v) = patch["computer_auto_allow_apps"].as_bool() {
        p.computer_auto_allow_apps = v;
    }
    if let Some(origin) = patch["allow_site"].as_str().and_then(normalize_origin) {
        p.blocked_sites.retain(|s| s != &origin);
        p.allowed_sites.push(origin);
    }
    if let Some(origin) = patch["revoke_site"].as_str().and_then(normalize_origin) {
        p.allowed_sites.retain(|s| s != &origin);
    }
    if let Some(origin) = patch["block_site"].as_str().and_then(normalize_origin) {
        p.allowed_sites.retain(|s| s != &origin);
        p.blocked_sites.push(origin);
    }
    if let Some(origin) = patch["unblock_site"].as_str().and_then(normalize_origin) {
        p.blocked_sites.retain(|s| s != &origin);
    }
    if let Some(app) = patch["allow_app"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        p.blocked_apps.retain(|a| !a.eq_ignore_ascii_case(app));
        p.allowed_apps.push(app.to_string());
    }
    if let Some(app) = patch["revoke_app"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        p.allowed_apps.retain(|a| !a.eq_ignore_ascii_case(app));
    }
    if let Some(app) = patch["block_app"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        p.allowed_apps.retain(|a| !a.eq_ignore_ascii_case(app));
        p.blocked_apps.push(app.to_string());
    }
    if let Some(app) = patch["unblock_app"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        p.blocked_apps.retain(|a| !a.eq_ignore_ascii_case(app));
    }
    save_policy(p)
}

pub fn normalize_origin(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let parsed = Url::parse(&with_scheme).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" { None } else { Some(origin) }
}

fn dedup_normalized_origins(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if let Some(norm) = normalize_origin(&item)
            && seen.insert(norm.clone())
        {
            out.push(norm);
        }
    }
    out
}

fn dedup_strings(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Origins currently allowed for `session` (persistent + session-scoped).
pub fn allowed_sites_for(session: &str) -> Vec<String> {
    let p = policy();
    let mut set: HashSet<String> = p.allowed_sites.into_iter().collect();
    if let Some(s) = session_sites().lock().unwrap().get(session) {
        set.extend(s.iter().cloned());
    }
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort();
    out
}

pub fn allow_site_for_session(session: &str, origin: &str) {
    if let Some(norm) = normalize_origin(origin) {
        session_sites()
            .lock()
            .unwrap()
            .entry(session.to_string())
            .or_default()
            .insert(norm);
    }
}

pub fn allow_app_for_session(session: &str, bundle_id: &str) {
    let b = bundle_id.trim();
    if !b.is_empty() {
        session_apps()
            .lock()
            .unwrap()
            .entry(session.to_string())
            .or_default()
            .insert(b.to_ascii_lowercase());
    }
}

pub fn clear_session(session: &str) {
    session_sites().lock().unwrap().remove(session);
    session_apps().lock().unwrap().remove(session);
}

pub fn is_site_blocked(origin: &str) -> bool {
    let Some(norm) = normalize_origin(origin) else {
        return false;
    };
    policy().blocked_sites.iter().any(|b| b == &norm)
}

pub fn is_site_allowed(session: &str, origin: &str) -> bool {
    let Some(norm) = normalize_origin(origin) else {
        return false;
    };
    let p = policy();
    if p.blocked_sites.iter().any(|b| b == &norm) {
        return false;
    }
    if p.browser_auto_allow_sites || p.allowed_sites.iter().any(|s| s == &norm) {
        return true;
    }
    session_sites()
        .lock()
        .unwrap()
        .get(session)
        .is_some_and(|set| set.contains(&norm))
}

pub fn is_app_allowed(session: &str, bundle_id: &str) -> bool {
    let key = bundle_id.trim().to_ascii_lowercase();
    let p = policy();
    if p.blocked_apps.iter().any(|b| b.eq_ignore_ascii_case(&key)) {
        return false;
    }
    if p.computer_auto_allow_apps || p.allowed_apps.iter().any(|a| a.eq_ignore_ascii_case(&key)) {
        return true;
    }
    session_apps()
        .lock()
        .unwrap()
        .get(session)
        .is_some_and(|set| set.contains(&key))
}

/// Ensure `origin` is approved for user-browser automation in `session`.
/// Prompts CodeAny Desktop interactively when open; otherwise returns a clear
/// `approval_required` error with the CLI command to grant access.
pub async fn require_site_approval(session: &str, origin: &str, tool: &str) -> Result<()> {
    let norm = normalize_origin(origin).ok_or_else(|| anyhow!("invalid site origin `{origin}`"))?;
    if is_site_blocked(&norm) {
        bail!("site_blocked: {norm} is blocked by CodeAny automation policy");
    }
    if is_site_allowed(session, &norm) {
        return Ok(());
    }
    match crate::device_cli::request_automation_approval("browser_site", &norm, &norm, tool).await {
        Ok(decision) => match decision.as_str() {
            "allow_always" => {
                let _ = update_policy(&json!({ "allow_site": norm }));
                allow_site_for_session(session, &norm);
                Ok(())
            }
            "allow_session" => {
                allow_site_for_session(session, &norm);
                Ok(())
            }
            "allow" => Ok(()),
            other => bail!("site_approval_denied: unexpected decision `{other}`"),
        },
        Err(err) => {
            let msg = format!("{err:#}");
            if msg.contains("declined") {
                bail!("site_approval_denied: the user denied browser access to {norm}");
            }
            bail!(
                "site_approval_required: browser access to {norm} needs user approval. \
                 Approve in CodeAny Desktop or run `codeany browser allow-site {norm}`."
            );
        }
    }
}

/// Ensure `bundle_id` is approved for macOS Computer Use in `session`.
pub async fn require_app_approval(
    session: &str,
    bundle_id: &str,
    display_name: &str,
    tool: &str,
) -> Result<()> {
    let key = bundle_id.trim();
    if key.is_empty() {
        bail!("app bundle_id is required");
    }
    let p = policy();
    if p.blocked_apps.iter().any(|b| b.eq_ignore_ascii_case(key)) {
        bail!("app_blocked: {display_name} ({key}) is blocked by CodeAny automation policy");
    }
    if is_app_allowed(session, key) {
        return Ok(());
    }
    let label = if display_name.is_empty() || display_name.eq_ignore_ascii_case(key) {
        key.to_string()
    } else {
        format!("{display_name} ({key})")
    };
    match crate::device_cli::request_automation_approval("computer_app", key, &label, tool).await {
        Ok(decision) => match decision.as_str() {
            "allow_always" => {
                let _ = update_policy(&json!({ "allow_app": key }));
                allow_app_for_session(session, key);
                Ok(())
            }
            "allow_session" => {
                allow_app_for_session(session, key);
                Ok(())
            }
            "allow" => Ok(()),
            other => bail!("app_approval_denied: unexpected decision `{other}`"),
        },
        Err(err) => {
            let msg = format!("{err:#}");
            if msg.contains("declined") {
                bail!("app_approval_denied: the user denied Computer Use access to {label}");
            }
            bail!(
                "app_approval_required: Computer Use access to {label} needs user approval. \
                 Approve in CodeAny Desktop or run `codeany computer allow-app {key}`."
            );
        }
    }
}

/// Save a base64-encoded screenshot into `~/.codeany/tmp/shots/` and prune
/// screenshots older than 24 hours.
pub fn save_shot(prefix: &str, mime: &str, base64_data: &str) -> Result<PathBuf> {
    let dir = crate::paths::shots_dir();
    std::fs::create_dir_all(&dir)?;
    let should_prune = {
        let mut last = LAST_SHOT_PRUNE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap();
        let due = last.is_none_or(|t| t.elapsed() >= SHOT_PRUNE_INTERVAL);
        if due {
            *last = Some(Instant::now());
        }
        due
    };
    if should_prune {
        prune_old_shots(&dir, Duration::from_secs(24 * 3600));
    }
    let ext = match mime {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        _ => "png",
    };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let path = dir.join(format!("{prefix}-{ts}-{short}.{ext}"));
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64_data.trim())
        .context("invalid base64 image data")?;
    std::fs::write(&path, bytes)?;
    Ok(path)
}

fn prune_old_shots(dir: &std::path::Path, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
            && let Ok(modified) = meta.modified()
            && now.duration_since(modified).unwrap_or_default() > max_age
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Materialize `images: [{mime_type, data}]` into `screenshot_path` /
/// `screenshot_paths` when `include_images` is false (CLI output), or preserve
/// raw base64 images when `include_images` is true (MCP inline image blocks).
pub fn shape_output_images(result: &mut Value, prefix: &str, include_images: bool) {
    if include_images {
        return;
    }
    let Some(obj) = result.as_object_mut() else {
        return;
    };
    let Some(images) = obj.remove("images").and_then(|v| v.as_array().cloned()) else {
        return;
    };
    let mut paths = Vec::new();
    for img in images {
        let mime = img["mime_type"].as_str().unwrap_or("image/png");
        if let Some(data) = img["data"].as_str().filter(|s| !s.is_empty())
            && let Ok(path) = save_shot(prefix, mime, data)
        {
            paths.push(path.to_string_lossy().into_owned());
        }
    }
    if let Some(first) = paths.first() {
        obj.insert("screenshot_path".into(), json!(first));
    }
    if paths.len() > 1 {
        obj.insert("screenshot_paths".into(), json!(paths));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_origins_and_session_allowlists() {
        assert_eq!(normalize_origin("https://GitHub.com/foo/bar").as_deref(), Some("https://github.com"));
        assert_eq!(normalize_origin("example.com").as_deref(), Some("https://example.com"));
        assert_eq!(normalize_origin("http://127.0.0.1:3000/app").as_deref(), Some("http://127.0.0.1:3000"));
        assert_eq!(normalize_origin("chrome://settings"), None);

        let sid = format!("test-{}", uuid::Uuid::new_v4().simple());
        assert!(!is_site_allowed(&sid, "https://example.com"));
        allow_site_for_session(&sid, "https://example.com/page");
        assert!(is_site_allowed(&sid, "https://example.com"));
        clear_session(&sid);
        assert!(!is_site_allowed(&sid, "https://example.com"));
    }

    #[test]
    fn shapes_cli_screenshots_to_disk() {
        let dir = std::env::temp_dir().join(format!("codeany-shot-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let tiny_png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let bytes = base64::engine::general_purpose::STANDARD.decode(tiny_png).unwrap();
        let path = dir.join("test.png");
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), bytes.len());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
