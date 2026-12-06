//! Unified Browser Use engine:
//! - `user` mode: talks to the user's real Chrome/Edge/Brave/Arc browser via
//!   the CodeAny Browser Extension (`browser_bridge`), enforcing per-origin
//!   approvals through `automation::require_site_approval`.
//! - `headless` mode: falls back to CodeAny's persistent headless Chromium CDP
//!   daemon (`browser_host::ensure_chromium`) with full tab management,
//!   numbered interactive element snapshots (`[n]`), click/type/key/scroll/
//!   select/read/eval/screenshot, so servers and extension-less setups work
//!   seamlessly out of the box.
//! - `auto` mode (default): uses `user` mode when the CodeAny Browser Extension
//!   is connected, otherwise falls back to `headless` mode.

use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

use crate::{automation, browser_bridge, browser_host};

/// Normalize a short CLI/MCP browser action or full `browser_*` tool name.
pub fn resolve_tool_name(action: &str) -> Result<&'static str> {
    match action.trim() {
        "tabs" | "browser_tabs" => Ok("browser_tabs"),
        "open" | "browser_open" => Ok("browser_open"),
        "navigate" | "goto" | "browser_navigate" => Ok("browser_navigate"),
        "snapshot" | "browser_snapshot" => Ok("browser_snapshot"),
        "read" | "browser_read" => Ok("browser_read"),
        "click" | "browser_click" => Ok("browser_click"),
        "type" | "browser_type" => Ok("browser_type"),
        "key" | "browser_key" => Ok("browser_key"),
        "scroll" | "browser_scroll" => Ok("browser_scroll"),
        "select" | "browser_select" => Ok("browser_select"),
        "wait" | "browser_wait" => Ok("browser_wait"),
        "screenshot" | "shot" | "browser_screenshot" => Ok("browser_screenshot"),
        "eval" | "browser_eval" => Ok("browser_eval"),
        "steps" | "browser_steps" => Ok("browser_steps"),
        "close" | "browser_close" => Ok("browser_close"),
        other => bail!(
            "unknown browser action `{other}` (expected: tabs, open, navigate, snapshot, read, click, type, key, scroll, select, wait, screenshot, eval, steps, close)"
        ),
    }
}

/// Report current Browser Use availability (extension connection + headless Chromium + policy).
pub async fn status() -> Value {
    let policy = automation::policy();
    let ext = browser_bridge::extension_info().await;
    let host_registered = browser_bridge::native_host_registered();
    let chromium = browser_host::find_chromium().map(|p| p.to_string_lossy().into_owned());
    let headless_tabs = headless_state().lock().await.tabs.len();
    let default_mode = if policy.browser_use_enabled && ext.is_some() {
        "user"
    } else if policy.headless_browser_enabled && chromium.is_some() {
        "headless"
    } else if ext.is_some() {
        "disabled"
    } else {
        "not_installed"
    };
    json!({
        "enabled": policy.browser_use_enabled,
        "headless_enabled": policy.headless_browser_enabled,
        "default_mode": default_mode,
        "extension_connected": ext.is_some(),
        "extension": ext,
        "host_name": browser_bridge::host_name(),
        "host_registered": host_registered,
        "headless_available": chromium.is_some(),
        "chromium_path": chromium,
        "headless_tabs": headless_tabs,
        "is_server_mode": crate::is_server_mode(),
        "platform": std::env::consts::OS,
        "auto_allow_sites": policy.browser_auto_allow_sites,
        "allowed_sites": policy.allowed_sites,
        "blocked_sites": policy.blocked_sites,
    })
}

pub async fn stop(session: &str) -> Value {
    let session = if session.trim().is_empty() { "default" } else { session.trim() };
    browser_bridge::stop_session(session).await;
    automation::clear_session(session);
    user_last_tab().lock().unwrap().remove(session);
    json!({ "ok": true, "session": session })
}

static USER_LAST_TAB: OnceLock<std::sync::Mutex<HashMap<String, u64>>> = OnceLock::new();

fn user_last_tab() -> &'static std::sync::Mutex<HashMap<String, u64>> {
    USER_LAST_TAB.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn normalize_browser_args(args: &mut Value) {
    let Some(obj) = args.as_object_mut() else {
        return;
    };
    if !obj.contains_key("element")
        && let Some(alias) = obj.remove("ref").or_else(|| obj.remove("target"))
    {
        if let Some(s) = alias.as_str()
            && let Ok(n) = s.trim().trim_matches(|c| c == '[' || c == ']').parse::<u64>()
        {
            obj.insert("element".into(), json!(n));
        } else {
            obj.insert("element".into(), alias);
        }
    }
}

/// Execute one browser action in `auto`, `user`, or `headless` mode.
pub async fn call(
    action: &str,
    args: Value,
    mode: &str,
    session: &str,
    include_images: bool,
) -> Result<Value> {
    let policy = automation::policy();
    let tool = resolve_tool_name(action)?;
    let session = if session.trim().is_empty() { "default" } else { session.trim() };
    let ext_connected = browser_bridge::is_connected().await;
    let chosen_mode = match mode.trim() {
        "" | "auto" => {
            if tool == "browser_eval" {
                if !policy.headless_browser_enabled {
                    bail!(
                        "headless_browser_disabled: `browser_eval` requires Headless Browser. \
                         Enable it in Settings → Automation or run `codeany browser enable-headless`."
                    );
                }
                "headless"
            } else if ext_connected && policy.browser_use_enabled {
                "user"
            } else if policy.headless_browser_enabled {
                "headless"
            } else if !ext_connected {
                bail!(
                    "extension_not_connected: CodeAny Browser Extension is not installed or connected. \
                     Install the extension in Chrome (Settings → Automation) or enable Headless Browser (`codeany browser enable-headless`)."
                );
            } else {
                bail!(
                    "browser_use_disabled: Browser Use is turned off. \
                     Enable it in Settings → Automation or run `codeany browser enable`."
                );
            }
        }
        "user" => {
            if !ext_connected {
                bail!(
                    "extension_not_connected: CodeAny Browser Extension is not connected. \
                     Install the extension in Chrome and check Settings → Automation."
                );
            }
            if !policy.browser_use_enabled {
                bail!(
                    "browser_use_disabled: Browser Use is turned off. \
                     Enable it in Settings → Automation or run `codeany browser enable`."
                );
            }
            "user"
        }
        "headless" => {
            if !policy.headless_browser_enabled {
                bail!(
                    "headless_browser_disabled: Headless Browser is turned off on this device. \
                     Enable it in Settings → Automation or run `codeany browser enable-headless`."
                );
            }
            "headless"
        }
        other => bail!("unknown browser mode `{other}` (expected: auto, user, headless)"),
    };

    let mut args = if args.is_object() { args } else { json!({}) };
    normalize_browser_args(&mut args);

    let mut result = if tool == "browser_steps" {
        call_steps(args, chosen_mode, session).await?
    } else {
        match chosen_mode {
            "user" => call_user_extension(tool, args, session).await?,
            _ => call_headless(tool, args).await?,
        }
    };
    if let Some(obj) = result.as_object_mut() {
        obj.entry("mode".to_string()).or_insert_with(|| json!(chosen_mode));
    }
    automation::shape_output_images(&mut result, "browser", include_images);
    Ok(result)
}

async fn call_steps(args: Value, chosen_mode: &str, session: &str) -> Result<Value> {
    let steps = args["steps"]
        .as_array()
        .ok_or_else(|| anyhow!("`steps` must be a JSON array of browser actions"))?;
    if steps.is_empty() {
        bail!("`steps` array must not be empty");
    }
    if steps.len() > 20 {
        bail!("`steps` supports at most 20 actions per call");
    }
    let mut current_tab = args["tab_id"].as_u64();
    let mut completed = Vec::with_capacity(steps.len());
    let mut last_result = json!({ "ok": true });

    for (idx, step) in steps.iter().enumerate() {
        let Some(mut step_obj) = step.as_object().cloned() else {
            bail!("step #{idx} must be a JSON object with an `action` field");
        };
        let step_action = step_obj
            .remove("action")
            .and_then(|v| v.as_str().map(str::to_string))
            .ok_or_else(|| anyhow!("step #{idx} is missing `action`"))?;
        let step_tool = resolve_tool_name(&step_action)?;
        if step_tool == "browser_steps" {
            bail!("nested `steps` actions are not supported");
        }
        if step_tool != "browser_tabs"
            && step_tool != "browser_open"
            && !step_obj.contains_key("tab_id")
            && let Some(tid) = current_tab
        {
            step_obj.insert("tab_id".into(), json!(tid));
        }
        let mut step_args = Value::Object(step_obj);
        normalize_browser_args(&mut step_args);

        let res = match chosen_mode {
            "user" => call_user_extension(step_tool, step_args, session).await?,
            _ => call_headless(step_tool, step_args).await?,
        };
        if let Some(tid) = res["tab_id"].as_u64() {
            current_tab = Some(tid);
        }
        if step_tool == "browser_close" {
            current_tab = None;
        }
        let summary = res["done"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| step_action.clone());
        completed.push(summary);
        last_result = res;
    }

    if let Some(obj) = last_result.as_object_mut() {
        obj.insert("steps_done".into(), json!(completed));
    }
    Ok(last_result)
}

async fn resolve_user_tab_id(session: &str) -> Result<u64> {
    if let Some(tid) = user_last_tab().lock().unwrap().get(session).copied() {
        return Ok(tid);
    }
    let allowed = automation::allowed_sites_for(session);
    let tabs_reply = browser_bridge::call_extension("browser_tabs", json!({}), session, &allowed)
        .await
        .map_err(|e| anyhow!("{e}"))?;
    let tabs = tabs_reply["tabs"].as_array();
    let chosen = tabs.and_then(|list| {
        list.iter()
            .find(|t| t["active"].as_bool() == Some(true))
            .or_else(|| list.last())
            .and_then(|t| t["tab_id"].as_u64())
    });
    chosen.ok_or_else(|| {
        anyhow!("no_tab: no tab is open in the CodeAny tab group (call browser open <url> first)")
    })
}

async fn call_user_extension(tool: &str, mut args: Value, session: &str) -> Result<Value> {
    if tool == "browser_eval" {
        bail!("browser_eval is only available in headless mode (pass mode: \"headless\")");
    }
    // Auto-default `tab_id` when omitted so agents don't fail on every follow-up action.
    let auto_filled_tab = if tool != "browser_tabs"
        && tool != "browser_open"
        && args["tab_id"].as_u64().is_none()
    {
        let tid = resolve_user_tab_id(session).await?;
        if let Some(obj) = args.as_object_mut() {
            obj.insert("tab_id".into(), json!(tid));
        }
        true
    } else {
        false
    };

    // If policy has auto-allow enabled and a URL is provided, pre-allow its origin in this session.
    if automation::policy().browser_auto_allow_sites
        && let Some(url) = args["url"].as_str()
        && let Some(origin) = automation::normalize_origin(url)
        && !automation::is_site_blocked(&origin)
    {
        automation::allow_site_for_session(session, &origin);
    }

    let allowed = automation::allowed_sites_for(session);
    let reply = match browser_bridge::call_extension(tool, args.clone(), session, &allowed).await {
        Ok(val) => Ok(val),
        Err(err) if err.code == "no_tab" && auto_filled_tab => {
            // Remembered tab was closed; refresh from live tab list once.
            user_last_tab().lock().unwrap().remove(session);
            let tid = resolve_user_tab_id(session).await?;
            if let Some(obj) = args.as_object_mut() {
                obj.insert("tab_id".into(), json!(tid));
            }
            browser_bridge::call_extension(tool, args.clone(), session, &allowed)
                .await
                .map_err(|e| anyhow!("{e}"))
        }
        Err(err) if err.code == "site_approval_required" => {
            let origin = err
                .origin
                .as_deref()
                .ok_or_else(|| anyhow!("{}", err.message))?;
            automation::require_site_approval(session, origin, tool).await?;
            // Include the just-approved origin even for one-time `allow`.
            let mut sites = automation::allowed_sites_for(session);
            if let Some(norm) = automation::normalize_origin(origin)
                && !sites.contains(&norm)
            {
                sites.push(norm);
            }
            browser_bridge::call_extension(tool, args, session, &sites)
                .await
                .map_err(|e| anyhow!("{e}"))
        }
        Err(err) => Err(anyhow!("{err}")),
    }?;

    if tool == "browser_close" {
        if let Some(closed) = reply["closed"].as_u64() {
            let mut map = user_last_tab().lock().unwrap();
            if map.get(session).copied() == Some(closed) {
                map.remove(session);
            }
        }
    } else if let Some(tid) = reply["tab_id"].as_u64() {
        user_last_tab().lock().unwrap().insert(session.to_string(), tid);
    }
    Ok(reply)
}

// ---- Headless Chromium CDP Engine ------------------------------------------

struct HeadlessTab {
    id: u64,
    target_id: String,
    cdp_url: String,
    url: String,
    title: String,
}

#[derive(Default)]
struct HeadlessState {
    next_id: u64,
    cdp_port: Option<u16>,
    tabs: HashMap<u64, HeadlessTab>,
}

static HEADLESS: OnceLock<Arc<Mutex<HeadlessState>>> = OnceLock::new();

fn headless_state() -> &'static Arc<Mutex<HeadlessState>> {
    HEADLESS.get_or_init(|| {
        Arc::new(Mutex::new(HeadlessState {
            next_id: 1,
            cdp_port: None,
            tabs: HashMap::new(),
        }))
    })
}

fn validate_headless_url(url: &str) -> Result<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        bail!("url is required");
    }
    let parsed = url::Url::parse(trimmed).with_context(|| format!("invalid URL `{trimmed}`"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("site_blocked: scheme `{}` is not permitted in browser automation", parsed.scheme());
    }
    let origin = parsed.origin().ascii_serialization();
    if automation::is_site_blocked(&origin) {
        bail!("site_blocked: {origin} is blocked by CodeAny automation policy");
    }
    Ok(parsed.to_string())
}

async fn call_headless(tool: &str, args: Value) -> Result<Value> {
    let port = browser_host::ensure_chromium().await?;
    {
        let mut g = headless_state().lock().await;
        if g.cdp_port != Some(port) {
            g.tabs.clear();
            g.cdp_port = Some(port);
        }
    }

    match tool {
        "browser_tabs" => {
            let g = headless_state().lock().await;
            let mut list: Vec<Value> = g
                .tabs
                .values()
                .map(|t| {
                    json!({
                        "tab_id": t.id,
                        "url": t.url,
                        "title": t.title,
                    })
                })
                .collect();
            list.sort_by_key(|v| v["tab_id"].as_u64().unwrap_or(0));
            Ok(json!({ "tabs": list }))
        }
        "browser_open" => {
            let url = validate_headless_url(args["url"].as_str().unwrap_or(""))?;
            let (target_id, cdp_url) = browser_host::create_page_target(port).await?;
            let tab_id = {
                let mut g = headless_state().lock().await;
                let id = g.next_id;
                g.next_id += 1;
                g.tabs.insert(
                    id,
                    HeadlessTab {
                        id,
                        target_id,
                        cdp_url: cdp_url.clone(),
                        url: url.clone(),
                        title: String::new(),
                    },
                );
                id
            };
            let ua_override = browser_host::user_agent_override(port).await;
            cdp_navigate(&cdp_url, &url, ua_override).await?;
            let snap = cdp_snapshot(&cdp_url, tab_id, args["screenshot"].as_bool().unwrap_or(false)).await?;
            update_tab_meta(tab_id, &snap).await;
            Ok(snap)
        }
        "browser_navigate" => {
            let (tab_id, cdp_url) = get_tab(&args).await?;
            let url = validate_headless_url(args["url"].as_str().unwrap_or(""))?;
            let ua_override = browser_host::user_agent_override(port).await;
            cdp_navigate(&cdp_url, &url, ua_override).await?;
            let snap = cdp_snapshot(&cdp_url, tab_id, args["screenshot"].as_bool().unwrap_or(false)).await?;
            update_tab_meta(tab_id, &snap).await;
            Ok(snap)
        }
        "browser_snapshot" => {
            let (tab_id, cdp_url) = get_tab(&args).await?;
            let snap = cdp_snapshot(&cdp_url, tab_id, args["screenshot"].as_bool().unwrap_or(false)).await?;
            update_tab_meta(tab_id, &snap).await;
            Ok(snap)
        }
        "browser_read" => {
            let (tab_id, cdp_url) = get_tab(&args).await?;
            let offset = args["offset"].as_u64().unwrap_or(0) as usize;
            let raw = cdp_eval(&cdp_url, "JSON.stringify({url: location.href, title: document.title, text: (document.body && document.body.innerText) || ''})").await?;
            let parsed: Value = serde_json::from_str(raw.as_str().unwrap_or("{}")).unwrap_or_default();
            let text = parsed["text"].as_str().unwrap_or("");
            let chars: Vec<char> = text.chars().collect();
            let chunk: String = chars.iter().skip(offset).take(8000).collect();
            let more = offset + 8000 < chars.len();
            Ok(json!({
                "tab_id": tab_id,
                "url": parsed["url"].as_str().unwrap_or(""),
                "title": parsed["title"].as_str().unwrap_or(""),
                "text": chunk,
                "offset": offset,
                "total_chars": chars.len(),
                "has_more": more,
            }))
        }
        "browser_click" => {
            let (tab_id, cdp_url) = get_tab(&args).await?;
            let done = if let Some(el) = args["element"].as_u64() {
                let js = format!(
                    "(() => {{ const el = document.querySelector('[data-codeany-ref=\"{el}\"]'); if (!el) return 'ERR:element [{el}] not found'; el.scrollIntoView({{block:'center'}}); el.focus(); el.click(); return 'clicked [{el}] ' + (el.tagName || '').toLowerCase(); }})()"
                );
                let res = cdp_eval(&cdp_url, &js).await?;
                let s = res.as_str().unwrap_or("");
                if let Some(msg) = s.strip_prefix("ERR:") {
                    bail!("{msg} — run snapshot again");
                }
                s.to_string()
            } else if let (Some(x), Some(y)) = (args["x"].as_f64(), args["y"].as_f64()) {
                cdp_click_xy(&cdp_url, x, y).await?;
                format!("clicked ({x:.0}, {y:.0})")
            } else {
                bail!("`element` or `x`/`y` is required for click");
            };
            tokio::time::sleep(Duration::from_millis(250)).await;
            let mut snap = cdp_snapshot(&cdp_url, tab_id, args["screenshot"].as_bool().unwrap_or(false)).await?;
            snap["done"] = json!(done);
            update_tab_meta(tab_id, &snap).await;
            Ok(snap)
        }
        "browser_type" => {
            let (tab_id, cdp_url) = get_tab(&args).await?;
            let text = args["text"].as_str().ok_or_else(|| anyhow!("`text` is required"))?;
            let clear = args["clear"].as_bool().unwrap_or(false);
            let submit = args["submit"].as_bool().unwrap_or(false);
            if let Some(el) = args["element"].as_u64() {
                let js = format!(
                    "(() => {{ const el = document.querySelector('[data-codeany-ref=\"{el}\"]'); if (!el) return 'ERR:element [{el}] not found'; el.scrollIntoView({{block:'center'}}); el.focus(); if ({clear} && 'value' in el) {{ el.value = ''; el.dispatchEvent(new Event('input', {{bubbles:true}})); }} return 'ok'; }})()"
                );
                let res = cdp_eval(&cdp_url, &js).await?;
                if let Some(msg) = res.as_str().and_then(|s| s.strip_prefix("ERR:")) {
                    bail!("{msg} — run snapshot again");
                }
            }
            cdp_insert_text(&cdp_url, text, submit).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;
            let mut snap = cdp_snapshot(&cdp_url, tab_id, args["screenshot"].as_bool().unwrap_or(false)).await?;
            snap["done"] = json!(format!("typed {} chars", text.chars().count()));
            update_tab_meta(tab_id, &snap).await;
            Ok(snap)
        }
        "browser_key" => {
            let (tab_id, cdp_url) = get_tab(&args).await?;
            let key = args["key"].as_str().ok_or_else(|| anyhow!("`key` is required"))?;
            cdp_press_key(&cdp_url, key).await?;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let mut snap = cdp_snapshot(&cdp_url, tab_id, args["screenshot"].as_bool().unwrap_or(false)).await?;
            snap["done"] = json!(format!("pressed {key}"));
            update_tab_meta(tab_id, &snap).await;
            Ok(snap)
        }
        "browser_scroll" => {
            let (tab_id, cdp_url) = get_tab(&args).await?;
            let dy = if let Some(d) = args["dy"].as_f64() {
                d
            } else {
                let amount = args["amount"].as_f64().unwrap_or(600.0);
                match args["direction"].as_str().unwrap_or("down") {
                    "up" => -amount,
                    _ => amount,
                }
            };
            let dx = args["dx"].as_f64().unwrap_or(0.0);
            let _ = cdp_eval(&cdp_url, &format!("window.scrollBy({dx}, {dy}); 'ok'")).await?;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let mut snap = cdp_snapshot(&cdp_url, tab_id, args["screenshot"].as_bool().unwrap_or(false)).await?;
            snap["done"] = json!(format!("scrolled ({dx:.0}, {dy:.0})"));
            update_tab_meta(tab_id, &snap).await;
            Ok(snap)
        }
        "browser_select" => {
            let (tab_id, cdp_url) = get_tab(&args).await?;
            let el = args["element"].as_u64().ok_or_else(|| anyhow!("`element` is required"))?;
            let value = args["value"]
                .as_str()
                .or_else(|| args["label"].as_str())
                .ok_or_else(|| anyhow!("`value` or `label` is required"))?;
            let val_js = serde_json::to_string(value)?;
            let js = format!(
                "(() => {{ const el = document.querySelector('[data-codeany-ref=\"{el}\"]'); if (!el) return 'ERR:element [{el}] not found'; const v = {val_js}; for (const opt of (el.options || [])) {{ if (opt.value === v || opt.textContent.trim() === v) {{ el.value = opt.value; el.dispatchEvent(new Event('change', {{bubbles:true}})); return 'selected ' + opt.value; }} }} return 'ERR:option not found'; }})()"
            );
            let res = cdp_eval(&cdp_url, &js).await?;
            if let Some(msg) = res.as_str().and_then(|s| s.strip_prefix("ERR:")) {
                bail!("{msg}");
            }
            let mut snap = cdp_snapshot(&cdp_url, tab_id, args["screenshot"].as_bool().unwrap_or(false)).await?;
            snap["done"] = json!(res.as_str().unwrap_or("selected"));
            update_tab_meta(tab_id, &snap).await;
            Ok(snap)
        }
        "browser_wait" => {
            let (tab_id, cdp_url) = get_tab(&args).await?;
            let ms = args["ms"].as_u64().unwrap_or(1000).min(30_000);
            if let Some(needle) = args["text"].as_str().filter(|s| !s.is_empty()) {
                let deadline = tokio::time::Instant::now() + Duration::from_millis(ms.max(5000));
                let needle_js = serde_json::to_string(needle)?;
                loop {
                    let found = cdp_eval(
                        &cdp_url,
                        &format!("Boolean(document.body && document.body.innerText.includes({needle_js}))"),
                    )
                    .await?
                    .as_bool()
                    .unwrap_or(false);
                    if found || tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            } else {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            let snap = cdp_snapshot(&cdp_url, tab_id, args["screenshot"].as_bool().unwrap_or(false)).await?;
            update_tab_meta(tab_id, &snap).await;
            Ok(snap)
        }
        "browser_screenshot" => {
            let (tab_id, cdp_url) = get_tab(&args).await?;
            let b64 = cdp_screenshot(&cdp_url).await?;
            let meta = cdp_eval(&cdp_url, "JSON.stringify({url: location.href, title: document.title})").await?;
            let parsed: Value = serde_json::from_str(meta.as_str().unwrap_or("{}")).unwrap_or_default();
            Ok(json!({
                "tab_id": tab_id,
                "url": parsed["url"].as_str().unwrap_or(""),
                "title": parsed["title"].as_str().unwrap_or(""),
                "images": [{ "mime_type": "image/png", "data": b64 }],
            }))
        }
        "browser_eval" => {
            let (tab_id, cdp_url) = get_tab(&args).await?;
            let expr = args["expression"]
                .as_str()
                .or_else(|| args["script"].as_str())
                .ok_or_else(|| anyhow!("`expression` is required for eval"))?;
            let value = cdp_eval(&cdp_url, expr).await?;
            Ok(json!({ "tab_id": tab_id, "value": value }))
        }
        "browser_close" => {
            let tab_id = resolve_tab_id(&args).await?;
            let removed = headless_state().lock().await.tabs.remove(&tab_id);
            if let Some(tab) = removed {
                browser_host::close_page_target(port, &tab.target_id).await;
                Ok(json!({ "closed": tab_id }))
            } else {
                bail!("no_tab: headless tab {tab_id} not found");
            }
        }
        other => bail!("unsupported headless browser tool `{other}`"),
    }
}

async fn resolve_tab_id(args: &Value) -> Result<u64> {
    if let Some(id) = args["tab_id"].as_u64() {
        return Ok(id);
    }
    let g = headless_state().lock().await;
    g.tabs
        .keys()
        .max()
        .copied()
        .ok_or_else(|| anyhow!("no_tab: no headless tab is open (call browser_open first)"))
}

async fn get_tab(args: &Value) -> Result<(u64, String)> {
    let id = resolve_tab_id(args).await?;
    let g = headless_state().lock().await;
    let tab = g
        .tabs
        .get(&id)
        .ok_or_else(|| anyhow!("no_tab: headless tab {id} not found"))?;
    Ok((tab.id, tab.cdp_url.clone()))
}

async fn update_tab_meta(tab_id: u64, snap: &Value) {
    let mut g = headless_state().lock().await;
    if let Some(tab) = g.tabs.get_mut(&tab_id) {
        if let Some(url) = snap["url"].as_str() {
            tab.url = url.to_string();
        }
        if let Some(title) = snap["title"].as_str() {
            tab.title = title.to_string();
        }
    }
}

// ---- Low-level CDP helpers -------------------------------------------------

async fn cdp_send_wait(
    tx: &mut futures::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
        Message,
    >,
    rx: &mut futures::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    >,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    let payload = json!({ "id": id, "method": method, "params": params }).to_string();
    tx.send(Message::Text(payload.into())).await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(Ok(msg)) = rx.next().await {
            if let Message::Text(text) = msg
                && let Ok(val) = serde_json::from_str::<Value>(&text)
                && val["id"].as_u64() == Some(id)
            {
                if let Some(err) = val.get("error") {
                    bail!("CDP {method} error: {}", err["message"].as_str().unwrap_or(&err.to_string()));
                }
                return Ok(val["result"].clone());
            }
        }
        bail!("CDP connection closed while waiting for {method}");
    })
    .await
    .with_context(|| format!("timed out waiting for CDP {method}"))?
}

async fn cdp_command(cdp_url: &str, commands: &[(&str, Value)]) -> Result<Vec<Value>> {
    let (ws, _) = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(cdp_url))
        .await
        .context("timed out connecting to Chromium CDP")??;
    let (mut tx, mut rx) = ws.split();
    let mut results = Vec::with_capacity(commands.len());
    for (idx, (method, params)) in commands.iter().enumerate() {
        let reply = cdp_send_wait(&mut tx, &mut rx, (idx + 1) as u64, method, params.clone()).await?;
        results.push(reply);
    }
    let _ = tx.close().await;
    Ok(results)
}

async fn cdp_navigate(cdp_url: &str, url: &str, ua_override: Option<Value>) -> Result<()> {
    let (ws, _) = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(cdp_url))
        .await
        .context("timed out connecting to Chromium CDP")??;
    let (mut tx, mut rx) = ws.split();
    let mut id = 1u64;
    if let Some(params) = ua_override {
        let _ = cdp_send_wait(&mut tx, &mut rx, id, "Emulation.setUserAgentOverride", params).await;
        id += 1;
    }
    cdp_send_wait(&mut tx, &mut rx, id, "Page.enable", json!({})).await?;
    id += 1;
    cdp_send_wait(&mut tx, &mut rx, id, "Page.navigate", json!({ "url": url })).await?;
    id += 1;
    // Keep this CDP session open while polling `document.readyState` so the UA
    // override remains active throughout the initial page load and subresources.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let eval = cdp_send_wait(
            &mut tx,
            &mut rx,
            id,
            "Runtime.evaluate",
            json!({ "expression": "document.readyState", "returnByValue": true }),
        )
        .await;
        id += 1;
        let state = eval
            .ok()
            .and_then(|v| v["result"]["value"].as_str().map(str::to_string));
        if matches!(state.as_deref(), Some("interactive" | "complete"))
            || tokio::time::Instant::now() >= deadline
        {
            break;
        }
    }
    let _ = tx.close().await;
    Ok(())
}

async fn cdp_eval(cdp_url: &str, expression: &str) -> Result<Value> {
    let res = cdp_command(
        cdp_url,
        &[(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
            }),
        )],
    )
    .await?;
    let first = res.into_iter().next().unwrap_or(Value::Null);
    if let Some(exc) = first.get("exceptionDetails") {
        let msg = exc["exception"]["description"]
            .as_str()
            .or_else(|| exc["text"].as_str())
            .unwrap_or("JS evaluation error");
        bail!("{msg}");
    }
    Ok(first["result"]["value"].clone())
}

async fn cdp_screenshot(cdp_url: &str) -> Result<String> {
    let res = cdp_command(cdp_url, &[("Page.captureScreenshot", json!({ "format": "png" }))]).await?;
    res.first()
        .and_then(|r| r["data"].as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("CDP Page.captureScreenshot returned no data"))
}

async fn cdp_click_xy(cdp_url: &str, x: f64, y: f64) -> Result<()> {
    cdp_command(
        cdp_url,
        &[
            ("Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y })),
            ("Input.dispatchMouseEvent", json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 })),
            ("Input.dispatchMouseEvent", json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 })),
        ],
    )
    .await?;
    Ok(())
}

async fn cdp_insert_text(cdp_url: &str, text: &str, submit: bool) -> Result<()> {
    let mut cmds = vec![("Input.insertText", json!({ "text": text }))];
    if submit {
        cmds.push(("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "text": "\r" })));
        cmds.push(("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13 })));
    }
    cdp_command(cdp_url, &cmds).await?;
    Ok(())
}

async fn cdp_press_key(cdp_url: &str, key: &str) -> Result<()> {
    let key_code = match key {
        "Enter" => 13,
        "Tab" => 9,
        "Escape" => 27,
        "Backspace" => 8,
        "ArrowUp" => 38,
        "ArrowDown" => 40,
        "ArrowLeft" => 37,
        "ArrowRight" => 39,
        "Space" | " " => 32,
        _ => 0,
    };
    cdp_command(
        cdp_url,
        &[
            ("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": key, "windowsVirtualKeyCode": key_code })),
            ("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": key, "windowsVirtualKeyCode": key_code })),
        ],
    )
    .await?;
    Ok(())
}

const SNAPSHOT_JS: &str = r#"(() => {
  const MAX = 160;
  const sel = 'a[href],button,input,textarea,select,[role="button"],[role="link"],[role="textbox"],[role="checkbox"],[role="tab"],[role="menuitem"],[contenteditable="true"]';
  document.querySelectorAll('[data-codeany-ref]').forEach(el => el.removeAttribute('data-codeany-ref'));
  const lines = [];
  let n = 0;
  for (const el of document.querySelectorAll(sel)) {
    if (n >= MAX) break;
    const rect = el.getBoundingClientRect();
    const style = window.getComputedStyle(el);
    if (rect.width < 2 || rect.height < 2 || style.visibility === 'hidden' || style.display === 'none') continue;
    n += 1;
    el.setAttribute('data-codeany-ref', String(n));
    const role = el.getAttribute('role') || el.tagName.toLowerCase();
    const label = (el.getAttribute('aria-label') || el.innerText || el.getAttribute('placeholder') || el.getAttribute('name') || el.getAttribute('title') || '').replace(/\s+/g, ' ').trim().slice(0, 90);
    const val = (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT') && el.type !== 'password' && el.value ? ` value=${JSON.stringify(String(el.value).slice(0, 40))}` : '';
    const href = el.tagName === 'A' && el.getAttribute('href') ? ` href=${JSON.stringify(el.getAttribute('href').slice(0, 80))}` : '';
    lines.push(`[${n}] ${role} ${JSON.stringify(label)}${val}${href}`);
  }
  const headings = Array.from(document.querySelectorAll('h1,h2,h3')).map(h => h.innerText.replace(/\s+/g, ' ').trim()).filter(Boolean).slice(0, 10);
  return JSON.stringify({
    url: location.href,
    origin: location.origin,
    title: document.title || '',
    elements: n,
    truncated: n >= MAX,
    headings,
    tree: lines.join('\n'),
  });
})()"#;

async fn cdp_snapshot(cdp_url: &str, tab_id: u64, with_screenshot: bool) -> Result<Value> {
    let raw = cdp_eval(cdp_url, SNAPSHOT_JS).await?;
    let mut parsed: Value = serde_json::from_str(raw.as_str().unwrap_or("{}")).unwrap_or_else(|_| json!({}));
    if let Some(obj) = parsed.as_object_mut() {
        obj.insert("tab_id".into(), json!(tab_id));
        obj.insert("state_id".into(), json!(uuid::Uuid::new_v4().simple().to_string()[..12].to_string()));
        if with_screenshot
            && let Ok(b64) = cdp_screenshot(cdp_url).await
        {
            obj.insert("images".into(), json!([{ "mime_type": "image/png", "data": b64 }]));
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_browser_action_aliases() {
        assert_eq!(resolve_tool_name("tabs").unwrap(), "browser_tabs");
        assert_eq!(resolve_tool_name("goto").unwrap(), "browser_navigate");
        assert_eq!(resolve_tool_name("shot").unwrap(), "browser_screenshot");
        assert_eq!(resolve_tool_name("browser_eval").unwrap(), "browser_eval");
        assert!(resolve_tool_name("unknown").is_err());
    }

    #[test]
    fn validates_headless_urls() {
        assert!(validate_headless_url("https://example.com").is_ok());
        assert!(validate_headless_url("http://127.0.0.1:3000/test").is_ok());
        assert!(validate_headless_url("chrome://settings").is_err());
        assert!(validate_headless_url("file:///etc/passwd").is_err());
    }
}
