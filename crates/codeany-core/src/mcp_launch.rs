//! Automatic MCP server launch argument generation and minimal automation
//! MCP registration (`codeany_automation`: browser + computer only) for local
//! agent sessions.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

/// MCP server key registered in external agent config files for minimal
/// Browser Use & Computer Use automation (1–2 tools only; all other CodeAny
/// capabilities stay on Skills + CLI to keep agent context lean).
pub const AUTOMATION_MCP_NAME: &str = "codeany_automation";

/// Whether `protocol` supports automatic session MCP injection via CLI `extra_args`.
pub fn supports_auto_inject(protocol: agl::agents::Protocol) -> bool {
    matches!(protocol, agl::agents::Protocol::Claude | agl::agents::Protocol::Codex)
}

/// Which minimal automation MCP domains (`browser`, `computer`) are currently
/// enabled by `policy` on this machine.
pub fn enabled_automation_domains(policy: &crate::automation::Policy) -> Vec<&'static str> {
    let mut domains = Vec::new();
    if policy.browser_use_enabled || policy.headless_browser_enabled {
        domains.push("browser");
    }
    if crate::computer_use::supported() && policy.computer_use_enabled {
        domains.push("computer");
    }
    domains
}

/// Extra CLI arguments that attach the built-in `codeany_tasks` MCP server
/// (scheduled tasks + AGC peer direct-messaging + connectors + core tools,
/// bound to `thread_id`) to a local Claude or Codex session.
pub fn session_extra_args(
    protocol: agl::agents::Protocol,
    thread_id: u64,
    access: &str,
    from_agent: Option<&str>,
) -> Option<Vec<String>> {
    if !supports_auto_inject(protocol) {
        return None;
    }
    let exe = std::env::current_exe().ok()?.to_string_lossy().into_owned();
    let home = std::env::var_os("CODEANY_HOME").map(|v| v.to_string_lossy().into_owned());
    let with_connectors = crate::connany::is_enabled();
    let policy = crate::automation::policy();
    // Codex already loads its native bundled browser & computer-use plugins
    // (fixed in sync_codex_dir), so auto-inject CodeAny's browser/computer MCP
    // tools into Claude sessions (where native computer/browser tools aren't
    // bundled) while keeping CLI/skills available to all agents.
    let with_browser = protocol == agl::agents::Protocol::Claude
        && (policy.browser_use_enabled || policy.headless_browser_enabled);
    let with_computer = protocol == agl::agents::Protocol::Claude
        && crate::computer_use::supported()
        && policy.computer_use_enabled;
    Some(build_session_extra_args_with_automation(
        protocol,
        &exe,
        home.as_deref(),
        thread_id,
        access,
        from_agent,
        with_connectors,
        with_browser,
        with_computer,
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigFormat {
    /// Standard `{ "mcpServers": { "<name>": { "command": ..., "args": [...], "env"?: {...} } } }`.
    McpServers,
    /// OpenCode `{ "mcp": { "<name>": { "type": "local", "command": [...], "enabled": true, "environment"?: {...} } } }`.
    OpenCode,
}

struct AgentMcpTarget {
    root: PathBuf,
    config_path: PathBuf,
    format: ConfigFormat,
}

fn automation_mcp_target_for_agent(
    base_agent: &str,
    user_home: &Path,
    kiro_home: Option<&Path>,
) -> Option<AgentMcpTarget> {
    match base_agent {
        "antigravity" => {
            let root = user_home.join(".gemini");
            Some(AgentMcpTarget {
                config_path: root.join("config").join("mcp_config.json"),
                root,
                format: ConfigFormat::McpServers,
            })
        }
        "gemini" => {
            let root = user_home.join(".gemini");
            Some(AgentMcpTarget {
                config_path: root.join("settings.json"),
                root,
                format: ConfigFormat::McpServers,
            })
        }
        "cursor" => {
            let root = user_home.join(".cursor");
            Some(AgentMcpTarget {
                config_path: root.join("mcp.json"),
                root,
                format: ConfigFormat::McpServers,
            })
        }
        "kiro" => {
            let root = kiro_home
                .map(Path::to_path_buf)
                .unwrap_or_else(|| user_home.join(".kiro"));
            Some(AgentMcpTarget {
                config_path: root.join("settings").join("mcp.json"),
                root,
                format: ConfigFormat::McpServers,
            })
        }
        "opencode" => {
            let root = user_home.join(".config").join("opencode");
            Some(AgentMcpTarget {
                config_path: root.join("opencode.json"),
                root,
                format: ConfigFormat::OpenCode,
            })
        }
        _ => None,
    }
}

fn all_automation_mcp_targets(user_home: &Path, kiro_home: Option<&Path>) -> Vec<AgentMcpTarget> {
    ["antigravity", "gemini", "cursor", "kiro", "opencode"]
        .into_iter()
        .filter_map(|agent| automation_mcp_target_for_agent(agent, user_home, kiro_home))
        .collect()
}

fn build_automation_mcp_entry(
    format: ConfigFormat,
    exe: &str,
    codeany_home: Option<&str>,
    domains: &[&str],
) -> Value {
    let domains_csv = domains.join(",");
    match format {
        ConfigFormat::McpServers => {
            let mut entry = json!({
                "command": exe,
                "args": ["mcp", "--domains", domains_csv],
            });
            if let Some(home) = codeany_home.filter(|s| !s.trim().is_empty()) {
                entry["env"] = json!({ "CODEANY_HOME": home });
            }
            entry
        }
        ConfigFormat::OpenCode => {
            let mut entry = json!({
                "type": "local",
                "command": [exe, "mcp", "--domains", domains_csv],
                "enabled": true,
            });
            if let Some(home) = codeany_home.filter(|s| !s.trim().is_empty()) {
                entry["environment"] = json!({ "CODEANY_HOME": home });
            }
            entry
        }
    }
}

fn upsert_or_remove_mcp_entry(
    config_path: &Path,
    format: ConfigFormat,
    entry: Option<Value>,
) -> std::io::Result<bool> {
    let container_key = match format {
        ConfigFormat::McpServers => "mcpServers",
        ConfigFormat::OpenCode => "mcp",
    };

    let existing_raw = match std::fs::read_to_string(config_path) {
        Ok(raw) => Some(raw),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };

    // Never create new config files just to remove a disabled entry.
    if entry.is_none() && existing_raw.is_none() {
        return Ok(false);
    }

    let mut root: Value = match existing_raw.as_deref() {
        None => json!({}),
        Some(raw) if raw.trim().is_empty() => json!({}),
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(v) if v.is_object() => v,
            // Do not clobber non-standard or hand-edited invalid JSON/JSONC files.
            _ => return Ok(false),
        },
    };

    let Some(root_obj) = root.as_object_mut() else {
        return Ok(false);
    };

    let changed = match entry {
        Some(new_val) => {
            let container = root_obj
                .entry(container_key.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            let Some(servers) = container.as_object_mut() else {
                return Ok(false);
            };
            if servers.get(AUTOMATION_MCP_NAME) == Some(&new_val) {
                false
            } else {
                servers.insert(AUTOMATION_MCP_NAME.to_string(), new_val);
                true
            }
        }
        None => {
            let Some(servers) = root_obj.get_mut(container_key).and_then(Value::as_object_mut) else {
                return Ok(false);
            };
            servers.remove(AUTOMATION_MCP_NAME).is_some()
        }
    };

    if !changed {
        return Ok(false);
    }

    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut rendered = serde_json::to_string_pretty(&root).map_err(std::io::Error::other)?;
    rendered.push('\n');
    std::fs::write(config_path, rendered)?;
    Ok(true)
}

/// Synchronize the minimal `codeany_automation` MCP server (`browser` and/or
/// `computer` domains only) into every detected local agent config under
/// `user_home`. When `domains` is empty, removes `codeany_automation` while
/// leaving all other user MCP servers untouched.
pub fn sync_automation_mcp_configs_in(
    user_home: &Path,
    kiro_home: Option<&Path>,
    exe: &str,
    codeany_home: Option<&str>,
    domains: &[&str],
) -> Vec<PathBuf> {
    let mut updated = Vec::new();
    for target in all_automation_mcp_targets(user_home, kiro_home) {
        if !target.root.is_dir() {
            continue;
        }
        let entry = if domains.is_empty() {
            None
        } else {
            Some(build_automation_mcp_entry(target.format, exe, codeany_home, domains))
        };
        match upsert_or_remove_mcp_entry(&target.config_path, target.format, entry) {
            Ok(true) => updated.push(target.config_path),
            Ok(false) => {}
            Err(err) => eprintln!("codeany: sync automation MCP {}: {err}", target.config_path.display()),
        }
    }
    updated
}

/// Synchronize `codeany_automation` MCP configs on this machine according to
/// the current [`crate::automation::policy`]. No-op in unit tests so tests
/// never mutate the host user's agent configs.
pub fn sync_automation_mcp_configs() {
    #[cfg(test)]
    {
        return;
    }
    #[cfg(not(test))]
    {
        let user_home = crate::paths::user_home();
        if user_home.as_os_str().is_empty() {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let exe_str = exe.to_string_lossy();
        let codeany_home = std::env::var_os("CODEANY_HOME").map(|v| v.to_string_lossy().into_owned());
        let overrides = crate::agl_bridge::user_skill_home_overrides();
        let policy = crate::automation::policy();
        let domains = enabled_automation_domains(&policy);
        let _ = sync_automation_mcp_configs_in(
            &user_home,
            overrides.kiro_dir.as_deref(),
            &exe_str,
            codeany_home.as_deref(),
            &domains,
        );
    }
}

/// Whether `agent` has `codeany_browser` / `codeany_computer` available via MCP
/// on this machine (either per-session CLI injection for Claude, or synced
/// `codeany_automation` config for Antigravity / Gemini / Cursor / Kiro / OpenCode).
pub fn agent_has_automation_mcp(agent: &str, protocol: Option<agl::agents::Protocol>) -> bool {
    let policy = crate::automation::policy();
    let domains = enabled_automation_domains(&policy);
    if domains.is_empty() {
        return false;
    }
    if protocol == Some(agl::agents::Protocol::Claude) {
        return true;
    }
    if protocol == Some(agl::agents::Protocol::Codex) {
        return false;
    }
    let user_home = crate::paths::user_home();
    if user_home.as_os_str().is_empty() {
        return false;
    }
    let overrides = crate::agl_bridge::user_skill_home_overrides();
    let base = crate::agl_bridge::agent_base(agent);
    agent_has_automation_mcp_in(&base, &user_home, overrides.kiro_dir.as_deref())
}

pub fn agent_has_automation_mcp_in(
    base_agent: &str,
    user_home: &Path,
    kiro_home: Option<&Path>,
) -> bool {
    let Some(target) = automation_mcp_target_for_agent(base_agent, user_home, kiro_home) else {
        return false;
    };
    let Ok(raw) = std::fs::read_to_string(&target.config_path) else {
        return false;
    };
    let Ok(root) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let container_key = match target.format {
        ConfigFormat::McpServers => "mcpServers",
        ConfigFormat::OpenCode => "mcp",
    };
    root.get(container_key)
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key(AUTOMATION_MCP_NAME))
}

pub fn build_session_extra_args(
    protocol: agl::agents::Protocol,
    exe: &str,
    codeany_home: Option<&str>,
    thread_id: u64,
    access: &str,
    from_agent: Option<&str>,
    with_connectors: bool,
) -> Vec<String> {
    build_session_extra_args_with_automation(
        protocol,
        exe,
        codeany_home,
        thread_id,
        access,
        from_agent,
        with_connectors,
        false,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_session_extra_args_with_automation(
    protocol: agl::agents::Protocol,
    exe: &str,
    codeany_home: Option<&str>,
    thread_id: u64,
    access: &str,
    from_agent: Option<&str>,
    with_connectors: bool,
    with_browser: bool,
    with_computer: bool,
) -> Vec<String> {
    let mut mcp_args = vec![
        "mcp".to_string(),
        "--tasks-only".to_string(),
        "--with-peers".to_string(),
        "--thread".to_string(),
        thread_id.to_string(),
    ];
    if with_connectors {
        mcp_args.push("--with-connectors".to_string());
    }
    if with_browser {
        mcp_args.push("--with-browser".to_string());
    }
    if with_computer {
        mcp_args.push("--with-computer".to_string());
    }
    if let Some(from) = from_agent.filter(|s| !s.trim().is_empty()) {
        mcp_args.push("--from".to_string());
        mcp_args.push(from.to_string());
    }
    match protocol {
        agl::agents::Protocol::Claude => {
            let mut server = json!({
                "command": exe,
                "args": mcp_args,
            });
            if let Some(home) = codeany_home {
                server["env"] = json!({ "CODEANY_HOME": home });
            }
            let config = json!({ "mcpServers": { "codeany_tasks": server } });
            let mut args = vec!["--mcp-config".to_string(), config.to_string()];
            match access {
                "edit" => {
                    args.push("--allowedTools".to_string());
                    args.push("mcp__codeany_tasks__*".to_string());
                }
                "read_only" => {
                    args.push("--allowedTools".to_string());
                    let mut allowed = String::from(
                        "mcp__codeany_tasks__list_scheduled_tasks,mcp__codeany_tasks__list_peers,mcp__codeany_tasks__list_groups",
                    );
                    if with_connectors {
                        allowed.push_str(
                            ",mcp__codeany_tasks__list_connectors,mcp__codeany_tasks__search_connector_tools,mcp__codeany_tasks__describe_connector_tool,mcp__codeany_tasks__call_connector_read_tool",
                        );
                    }
                    args.push(allowed);
                }
                _ => {}
            }
            args
        }
        agl::agents::Protocol::Codex => {
            let mut args = vec![
                "-c".to_string(),
                format!("mcp_servers.codeany_tasks.command={}", serde_json::to_string(exe).unwrap_or_default()),
                "-c".to_string(),
                format!("mcp_servers.codeany_tasks.args={}", serde_json::to_string(&mcp_args).unwrap_or_default()),
            ];
            if let Some(home) = codeany_home {
                args.push("-c".to_string());
                args.push(format!(
                    "mcp_servers.codeany_tasks.env.CODEANY_HOME={}",
                    serde_json::to_string(home).unwrap_or_default()
                ));
            }
            args
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "codeany-mcp-launch-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn syncs_and_removes_minimal_automation_mcp_preserving_user_configs() {
        let home = temp_home("sync");
        // Simulate detected agent dirs: .gemini (Antigravity + Gemini), .cursor, .kiro, .config/opencode.
        std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        std::fs::create_dir_all(home.join(".kiro/settings")).unwrap();
        std::fs::create_dir_all(home.join(".config/opencode")).unwrap();

        // Empty mcp_config.json (common default) + existing user settings/servers.
        std::fs::write(home.join(".gemini/config/mcp_config.json"), "").unwrap();
        std::fs::write(
            home.join(".gemini/settings.json"),
            r#"{"ui":{"theme":"Default"},"mcpServers":{"existing":{"command":"foo"}}}"#,
        )
        .unwrap();
        std::fs::write(
            home.join(".config/opencode/opencode.json"),
            r#"{"model":"gpt","mcp":{"other":{"type":"local","command":["bar"]}}}"#,
        )
        .unwrap();

        let updated = sync_automation_mcp_configs_in(
            &home,
            None,
            "/Applications/CodeAny.app/Contents/MacOS/codeany",
            Some("/tmp/codeany-home"),
            &["browser", "computer"],
        );
        assert_eq!(updated.len(), 5);

        // Antigravity mcp_config.json
        let agy: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".gemini/config/mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            agy["mcpServers"][AUTOMATION_MCP_NAME]["command"],
            "/Applications/CodeAny.app/Contents/MacOS/codeany"
        );
        assert_eq!(
            agy["mcpServers"][AUTOMATION_MCP_NAME]["args"],
            json!(["mcp", "--domains", "browser,computer"])
        );
        assert_eq!(
            agy["mcpServers"][AUTOMATION_MCP_NAME]["env"]["CODEANY_HOME"],
            "/tmp/codeany-home"
        );

        // Gemini settings.json preserved existing fields & servers.
        let gemini: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".gemini/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(gemini["ui"]["theme"], "Default");
        assert_eq!(gemini["mcpServers"]["existing"]["command"], "foo");
        assert!(gemini["mcpServers"][AUTOMATION_MCP_NAME].is_object());

        // OpenCode opencode.json uses `mcp` with local command array.
        let opencode: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".config/opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(opencode["model"], "gpt");
        assert_eq!(opencode["mcp"]["other"]["type"], "local");
        assert_eq!(opencode["mcp"][AUTOMATION_MCP_NAME]["type"], "local");
        assert_eq!(
            opencode["mcp"][AUTOMATION_MCP_NAME]["command"],
            json!([
                "/Applications/CodeAny.app/Contents/MacOS/codeany",
                "mcp",
                "--domains",
                "browser,computer"
            ])
        );
        assert_eq!(
            opencode["mcp"][AUTOMATION_MCP_NAME]["environment"]["CODEANY_HOME"],
            "/tmp/codeany-home"
        );

        for agent in ["antigravity", "gemini", "cursor", "kiro", "opencode"] {
            assert!(agent_has_automation_mcp_in(agent, &home, None), "{agent}");
        }
        assert!(!agent_has_automation_mcp_in("pi", &home, None));

        // Idempotent second sync writes nothing.
        let again = sync_automation_mcp_configs_in(
            &home,
            None,
            "/Applications/CodeAny.app/Contents/MacOS/codeany",
            Some("/tmp/codeany-home"),
            &["browser", "computer"],
        );
        assert!(again.is_empty());

        // Disabling automation removes only `codeany_automation` and preserves user entries.
        let removed = sync_automation_mcp_configs_in(
            &home,
            None,
            "/Applications/CodeAny.app/Contents/MacOS/codeany",
            Some("/tmp/codeany-home"),
            &[],
        );
        assert_eq!(removed.len(), 5);

        let gemini_after: Value = serde_json::from_str(
            &std::fs::read_to_string(home.join(".gemini/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(gemini_after["mcpServers"]["existing"]["command"], "foo");
        assert!(gemini_after["mcpServers"].get(AUTOMATION_MCP_NAME).is_none());
        assert!(!agent_has_automation_mcp_in("antigravity", &home, None));
        assert!(!agent_has_automation_mcp_in("opencode", &home, None));

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn skips_missing_agent_dirs_and_invalid_json() {
        let home = temp_home("skip");
        std::fs::create_dir_all(home.join(".cursor")).unwrap();
        let bad = "// jsonc comment\n{ not valid json";
        std::fs::write(home.join(".cursor/mcp.json"), bad).unwrap();

        let updated = sync_automation_mcp_configs_in(&home, None, "codeany", None, &["computer"]);
        assert!(updated.is_empty());
        assert_eq!(std::fs::read_to_string(home.join(".cursor/mcp.json")).unwrap(), bad);
        assert!(!home.join(".gemini").exists());

        let _ = std::fs::remove_dir_all(&home);
    }
}
