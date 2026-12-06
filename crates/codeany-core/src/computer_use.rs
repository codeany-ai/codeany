//! Unified macOS Computer Use backed by `agl`'s built-in `__computer` helper,
//! gated by CodeAny's automation policy and per-app interactive approvals.

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use crate::{agl_bridge, automation};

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
        "action" | "computer_action" => Ok("computer_action"),
        "steps" | "computer_steps" => Ok("computer_steps"),
        other => bail!(
            "unknown computer action `{other}` (expected: apps, state, open, click, type, key, scroll, drag, set_value, action, steps)"
        ),
    }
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

    if !args.is_object() {
        args = json!({});
    }

    // Normalize common aliases and default `foreground: true` for interactive
    // input tools so occluded target windows are brought forward automatically
    // instead of failing with an interception error.
    if let Some(obj) = args.as_object_mut() {
        if !obj.contains_key("element")
            && let Some(alias) = obj.remove("ref").or_else(|| obj.remove("target"))
        {
            obj.insert("element".into(), alias);
        }
        if matches!(
            tool,
            "computer_click"
                | "computer_type"
                | "computer_key"
                | "computer_scroll"
                | "computer_drag"
                | "computer_steps"
        ) && !obj.contains_key("foreground")
        {
            obj.insert("foreground".into(), json!(true));
        }
        if tool == "computer_steps"
            && let Some(steps) = obj.get_mut("steps").and_then(Value::as_array_mut)
        {
            for step in steps {
                if let Some(step_obj) = step.as_object_mut()
                    && !step_obj.contains_key("element")
                    && let Some(alias) = step_obj.remove("ref").or_else(|| step_obj.remove("target"))
                {
                    step_obj.insert("element".into(), alias);
                }
            }
        }
    }

    // For any app-targeting tool, resolve & enforce CodeAny's per-app approval gate.
    if tool != "computer_list_apps" {
        let app_query = args["app"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("`app` is required for `{tool}` (app name or bundle id; run `codeany computer apps` first)"))?
            .to_string();
        let (bundle_id, display_name) = resolve_app_identity(&app_query).await;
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

async fn resolve_app_identity(query: &str) -> (String, String) {
    if let Ok(list) = agl_bridge::backend(None)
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
        let q = query.to_ascii_lowercase();
        if let Some(found) = apps.iter().find(|a| {
            a["bundle_id"].as_str().is_some_and(|b| b.eq_ignore_ascii_case(&q))
                || a["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(&q))
        }) {
            let bundle = found["bundle_id"].as_str().unwrap_or(query).to_string();
            let name = found["name"].as_str().unwrap_or(&bundle).to_string();
            return (bundle, name);
        }
    }
    (query.to_string(), query.to_string())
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
}
