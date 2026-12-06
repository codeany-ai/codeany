//! Unified macOS Computer Use backed by `agl`'s built-in `__computer` helper,
//! gated by CodeAny's automation policy and per-app interactive approvals.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use crate::{agl_bridge, automation};

/// Short-lived cache for `app query -> (bundle_id, display_name)` so repeated
/// actions in the same task don't re-resolve the target app on every call.
const RESOLVE_CACHE_TTL: Duration = Duration::from_secs(5);
static RESOLVE_CACHE: OnceLock<Mutex<HashMap<String, (Instant, String, String)>>> = OnceLock::new();

fn resolve_cache() -> &'static Mutex<HashMap<String, (Instant, String, String)>> {
    RESOLVE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn supported() -> bool {
    cfg!(target_os = "macos")
}

/// Normalize a short action alias (CLI/MCP) or full `computer_*` tool name.
pub fn resolve_tool_name(action: &str) -> Result<&'static str> {
    match action.trim() {
        "apps" | "list_apps" | "computer_list_apps" => Ok("computer_list_apps"),
        "state" | "get_state" | "computer_get_state" => Ok("computer_get_state"),
        "open" | "open_app" | "computer_open_app" => Ok("computer_open_app"),
        "click" | "computer_click" => Ok("computer_click"),
        "type" | "computer_type" => Ok("computer_type"),
        "key" | "computer_key" => Ok("computer_key"),
        "scroll" | "computer_scroll" => Ok("computer_scroll"),
        "drag" | "computer_drag" => Ok("computer_drag"),
        "set_value" | "set-value" | "computer_set_value" => Ok("computer_set_value"),
        "action" | "ax_action" | "computer_action" => Ok("computer_action"),
        "steps" | "computer_steps" => Ok("computer_steps"),
        other => bail!(
            "unknown computer action `{other}` (expected: apps, state, open, click, type, key, scroll, drag, set_value, action, steps)"
        ),
    }
}

fn resolve_step_tool_name(action: &str) -> Result<&'static str> {
    match action.trim() {
        "click" | "computer_click" => Ok("computer_click"),
        "type" | "computer_type" => Ok("computer_type"),
        "key" | "computer_key" => Ok("computer_key"),
        "scroll" | "computer_scroll" => Ok("computer_scroll"),
        "set_value" | "set-value" | "computer_set_value" => Ok("computer_set_value"),
        "action" | "ax_action" | "computer_action" => Ok("computer_action"),
        "wait" | "sleep" | "computer_wait" => Ok("computer_wait"),
        other => bail!(
            "unknown computer step `{other}` (expected: click, type, key, scroll, set_value, action, wait)"
        ),
    }
}

fn normalize_tool_args(tool: &str, obj: &mut serde_json::Map<String, Value>, default_foreground: Option<bool>) {
    if !obj.contains_key("element")
        && let Some(alias) = obj.remove("ref").or_else(|| obj.remove("target"))
    {
        obj.insert("element".into(), alias);
    }

    match tool {
        "computer_key" => {
            if !obj.contains_key("keys")
                && let Some(k) = obj.remove("key")
            {
                obj.insert("keys".into(), k);
            }
        }
        "computer_click" => {
            if !obj.contains_key("count") {
                if let Some(clicks) = obj.remove("clicks") {
                    obj.insert("count".into(), clicks);
                } else if obj.remove("double").and_then(|v| v.as_bool()).unwrap_or(false) {
                    obj.insert("count".into(), json!(2));
                }
            } else {
                obj.remove("clicks");
                obj.remove("double");
            }
        }
        "computer_drag" => {
            if !obj.contains_key("from")
                && let (Some(fx), Some(fy)) = (obj.remove("from_x"), obj.remove("from_y"))
            {
                obj.insert("from".into(), json!({ "x": fx, "y": fy }));
            }
            if !obj.contains_key("to")
                && let (Some(tx), Some(ty)) = (obj.remove("to_x"), obj.remove("to_y"))
            {
                obj.insert("to".into(), json!({ "x": tx, "y": ty }));
            }
        }
        "computer_action" => {
            if !obj.contains_key("action")
                && let Some(ax) = obj.remove("ax_action")
            {
                obj.insert("action".into(), ax);
            }
        }
        _ => {}
    }

    if let Some(fg) = default_foreground
        && matches!(
            tool,
            "computer_click" | "computer_type" | "computer_key" | "computer_scroll" | "computer_drag"
        )
        && !obj.contains_key("foreground")
    {
        obj.insert("foreground".into(), json!(fg));
    }
}

/// Normalize arguments for any Computer Use tool into the exact schema `agl` expects.
fn normalize_args(tool: &str, args: &mut Value) -> Result<()> {
    if !args.is_object() {
        *args = json!({});
    }
    let Some(obj) = args.as_object_mut() else {
        return Ok(());
    };

    let default_fg = if matches!(
        tool,
        "computer_click"
            | "computer_type"
            | "computer_key"
            | "computer_scroll"
            | "computer_drag"
            | "computer_steps"
    ) {
        Some(obj.get("foreground").and_then(Value::as_bool).unwrap_or(true))
    } else {
        None
    };

    normalize_tool_args(tool, obj, default_fg);

    if tool == "computer_steps" {
        if let Some(fg) = default_fg {
            obj.entry("foreground").or_insert_with(|| json!(fg));
        }
        if let Some(steps) = obj.get_mut("steps").and_then(Value::as_array_mut) {
            for (idx, step) in steps.iter_mut().enumerate() {
                let Some(mut step_obj) = step.as_object().cloned() else {
                    bail!("step {} must be a JSON object", idx + 1);
                };
                let raw_name = step_obj
                    .remove("tool")
                    .or_else(|| step_obj.remove("action"))
                    .and_then(|v| v.as_str().map(str::to_string))
                    .ok_or_else(|| anyhow!("step {} requires `action` (or `tool`)", idx + 1))?;
                let step_tool = resolve_step_tool_name(&raw_name)
                    .map_err(|e| anyhow!("step {}: {e}", idx + 1))?;

                let mut step_args = match step_obj.remove("args") {
                    Some(Value::Object(map)) => map,
                    Some(Value::Null) | None => serde_json::Map::new(),
                    Some(_) => bail!("step {}: `args` must be an object", idx + 1),
                };
                // Merge any flat sibling fields (e.g. `{"action":"click","x":380,"y":49}`)
                // into `args` so both concise and `{tool, args}` forms work identically.
                for (k, v) in step_obj {
                    step_args.entry(k).or_insert(v);
                }
                normalize_tool_args(step_tool, &mut step_args, default_fg);
                *step = json!({
                    "tool": step_tool,
                    "args": Value::Object(step_args),
                });
            }
        }
    }

    Ok(())
}

fn perm_granted(value: &Value) -> bool {
    value
        .as_bool()
        .unwrap_or_else(|| value.as_str().is_some_and(|s| s.eq_ignore_ascii_case("granted")))
}

/// Check (and optionally prompt for) macOS Accessibility & Screen Recording permissions.
pub async fn permissions(request: bool) -> Result<Value> {
    let policy = automation::policy();
    if !supported() {
        return Ok(json!({
            "supported": false,
            "enabled": policy.computer_use_enabled,
            "accessibility": false,
            "screen_recording": false,
            "auto_allow_apps": policy.computer_auto_allow_apps,
            "allowed_apps": policy.allowed_apps,
            "blocked_apps": policy.blocked_apps,
            "note": "Computer Use is currently supported on macOS only."
        }));
    }
    let reply = agl_bridge::backend(None)
        .call("computer.permissions", json!({ "request": request }))
        .await
        .unwrap_or_else(|err| {
            json!({
                "accessibility": "denied",
                "screen_recording": "denied",
                "error": format!("{err:#}"),
            })
        });
    let app_name = reply["app_name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if cfg!(debug_assertions) {
                "CodeAny Dev".to_string()
            } else {
                "CodeAny".to_string()
            }
        });
    Ok(json!({
        "supported": true,
        "enabled": policy.computer_use_enabled,
        "accessibility": perm_granted(&reply["accessibility"]),
        "screen_recording": perm_granted(&reply["screen_recording"]),
        "app_name": app_name,
        "auto_allow_apps": policy.computer_auto_allow_apps,
        "allowed_apps": policy.allowed_apps,
        "blocked_apps": policy.blocked_apps,
        "raw": reply,
    }))
}

/// Execute one Computer Use tool through the local `agl` daemon.
pub async fn call(
    action: &str,
    mut args: Value,
    session: &str,
    include_images: bool,
) -> Result<Value> {
    if !supported() {
        bail!("Computer Use requires macOS");
    }
    let policy = automation::policy();
    if !policy.computer_use_enabled {
        bail!(
            "computer_use_disabled: Computer Use is off on this Mac. \
             Turn it on in Settings → Automation or run `codeany computer enable`."
        );
    }
    let tool = resolve_tool_name(action)?;
    let session = if session.trim().is_empty() { "default" } else { session.trim() };

    // Normalize common aliases, concise `steps` syntax, and default
    // `foreground: true` for interactive input tools so occluded target
    // windows are brought forward automatically.
    normalize_args(tool, &mut args)?;

    // For any app-targeting tool, resolve & enforce CodeAny's per-app approval gate.
    if tool != "computer_list_apps" {
        let app_query = args["app"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("`app` is required for `{tool}` (app name or bundle id; run `codeany computer apps` first)"))?
            .to_string();
        let (bundle_id, display_name) =
            resolve_app_identity(&app_query, tool == "computer_open_app").await;
        automation::require_app_approval(session, &bundle_id, &display_name, tool).await?;
    }

    let mut result = agl_bridge::backend(None)
        .call(
            "tools.call",
            json!({
                "name": tool,
                "arguments": args,
                "session": session,
                "images": true,
            }),
        )
        .await?;

    automation::shape_output_images(&mut result, "computer", include_images);
    Ok(result)
}

async fn resolve_app_identity(query: &str, include_installed: bool) -> (String, String) {
    let cache_key = query.trim().to_ascii_lowercase();
    if let Ok(cache) = resolve_cache().lock()
        && let Some((at, bundle, name)) = cache.get(&cache_key)
        && at.elapsed() < RESOLVE_CACHE_TTL
    {
        return (bundle.clone(), name.clone());
    }

    // Fast path: lightweight `computer.resolve` scans CGWindowList (and
    // `/Applications` when opening an app) without enumerating every running
    // app's accessibility windows.
    match agl_bridge::backend(None)
        .call(
            "computer.resolve",
            json!({ "app": query, "installed": include_installed }),
        )
        .await
    {
        Ok(resolved) => {
            if let Some(bundle) = resolved["bundle_id"].as_str().filter(|s| !s.is_empty()) {
                let name = resolved["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(bundle)
                    .to_string();
                let bundle = bundle.to_string();
                cache_resolved(&cache_key, &bundle, &name);
                return (bundle, name);
            }
        }
        Err(err) => {
            // Only fall back to full `computer_list_apps` if talking to an older
            // `agl` daemon that doesn't expose `computer.resolve`.
            let msg = format!("{err:#}");
            if msg.contains("unknown method")
                && let Ok(list) = agl_bridge::backend(None)
                    .call(
                        "tools.call",
                        json!({
                            "name": "computer_list_apps",
                            "arguments": {},
                            "session": "resolve",
                            "images": false,
                        }),
                    )
                    .await
                && let Some(apps) = list["apps"].as_array()
            {
                if let Some(found) = apps.iter().find(|a| {
                    a["bundle_id"].as_str().is_some_and(|b| b.eq_ignore_ascii_case(&cache_key))
                        || a["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(&cache_key))
                }) {
                    let bundle = found["bundle_id"].as_str().unwrap_or(query).to_string();
                    let name = found["name"].as_str().unwrap_or(&bundle).to_string();
                    cache_resolved(&cache_key, &bundle, &name);
                    return (bundle, name);
                }
            }
        }
    }

    (query.to_string(), query.to_string())
}

fn cache_resolved(key: &str, bundle: &str, name: &str) {
    if let Ok(mut cache) = resolve_cache().lock() {
        if cache.len() > 128 {
            cache.retain(|_, (at, _, _)| at.elapsed() < RESOLVE_CACHE_TTL);
        }
        let now = Instant::now();
        cache.insert(key.to_string(), (now, bundle.to_string(), name.to_string()));
        cache.insert(bundle.to_ascii_lowercase(), (now, bundle.to_string(), name.to_string()));
    }
}

pub async fn stop(session: &str) -> Result<Value> {
    if !supported() {
        return Ok(json!({ "ok": true, "supported": false }));
    }
    let session = if session.trim().is_empty() { "default" } else { session.trim() };
    automation::clear_session(session);
    agl_bridge::backend(None)
        .call("computer.stop", json!({ "session": session }))
        .await
}

pub async fn reset(session: &str) -> Result<Value> {
    if !supported() {
        return Ok(json!({ "ok": true, "supported": false }));
    }
    let session = if session.trim().is_empty() { "default" } else { session.trim() };
    agl_bridge::backend(None)
        .call("computer.reset", json!({ "session": session }))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_short_and_full_tool_names() {
        assert_eq!(resolve_tool_name("apps").unwrap(), "computer_list_apps");
        assert_eq!(resolve_tool_name("computer_get_state").unwrap(), "computer_get_state");
        assert_eq!(resolve_tool_name("set-value").unwrap(), "computer_set_value");
        assert_eq!(resolve_tool_name("steps").unwrap(), "computer_steps");
        assert!(resolve_tool_name("nope").is_err());
    }

    #[test]
    fn parses_agl_string_and_bool_permission_states() {
        assert!(perm_granted(&json!("granted")));
        assert!(perm_granted(&json!("Granted")));
        assert!(perm_granted(&json!(true)));
        assert!(!perm_granted(&json!("denied")));
        assert!(!perm_granted(&json!(false)));
        assert!(!perm_granted(&Value::Null));
    }

    #[test]
    fn normalizes_key_click_and_drag_aliases() {
        let mut key_args = json!({ "app": "NeteaseMusic", "key": "cmd+f" });
        normalize_args("computer_key", &mut key_args).unwrap();
        assert_eq!(key_args["keys"], "cmd+f");
        assert!(key_args.get("key").is_none());
        assert_eq!(key_args["foreground"], true);

        let mut click_args = json!({ "app": "NeteaseMusic", "x": 100, "y": 200, "clicks": 2 });
        normalize_args("computer_click", &mut click_args).unwrap();
        assert_eq!(click_args["count"], 2);
        assert!(click_args.get("clicks").is_none());

        let mut double_args = json!({ "app": "NeteaseMusic", "x": 100, "y": 200, "double": true });
        normalize_args("computer_click", &mut double_args).unwrap();
        assert_eq!(double_args["count"], 2);

        let mut drag_args = json!({ "app": "NeteaseMusic", "from_x": 10, "from_y": 20, "to_x": 30, "to_y": 40 });
        normalize_args("computer_drag", &mut drag_args).unwrap();
        assert_eq!(drag_args["from"], json!({ "x": 10, "y": 20 }));
        assert_eq!(drag_args["to"], json!({ "x": 30, "y": 40 }));
    }

    #[test]
    fn normalizes_concise_and_native_steps_and_propagates_foreground() {
        let mut args = json!({
            "app": "NeteaseMusic",
            "steps": [
                { "action": "click", "x": 380, "y": 49, "double": true },
                { "action": "type", "text": "赵雷 我记得", "submit": true },
                { "action": "wait", "ms": 1200 },
                { "tool": "computer_key", "args": { "key": "return", "foreground": false } }
            ]
        });
        normalize_args("computer_steps", &mut args).unwrap();
        let steps = args["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0], json!({
            "tool": "computer_click",
            "args": { "x": 380, "y": 49, "count": 2, "foreground": true }
        }));
        assert_eq!(steps[1], json!({
            "tool": "computer_type",
            "args": { "text": "赵雷 我记得", "submit": true, "foreground": true }
        }));
        assert_eq!(steps[2], json!({
            "tool": "computer_wait",
            "args": { "ms": 1200 }
        }));
        assert_eq!(steps[3], json!({
            "tool": "computer_key",
            "args": { "keys": "return", "foreground": false }
        }));
    }

    #[test]
    fn preserves_clear_and_screenshot_flags_and_caches_resolved_apps() {
        let mut args = json!({
            "app": "Rex",
            "text": "hello",
            "clear": true,
            "submit": true,
            "screenshot": false
        });
        normalize_args("computer_type", &mut args).unwrap();
        assert_eq!(args["clear"], true);
        assert_eq!(args["submit"], true);
        assert_eq!(args["screenshot"], false);
        assert_eq!(args["foreground"], true);

        cache_resolved("neteasemusic", "com.netease.163music", "网易云音乐");
        let cache = resolve_cache().lock().unwrap();
        assert_eq!(
            cache.get("neteasemusic").map(|(_, b, n)| (b.as_str(), n.as_str())),
            Some(("com.netease.163music", "网易云音乐"))
        );
        assert_eq!(
            cache.get("com.netease.163music").map(|(_, b, n)| (b.as_str(), n.as_str())),
            Some(("com.netease.163music", "网易云音乐"))
        );
    }
}
