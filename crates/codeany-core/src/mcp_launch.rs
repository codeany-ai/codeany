//! Automatic MCP server launch argument generation for local agent sessions.

use serde_json::json;

/// Whether `protocol` supports automatic session MCP injection via CLI `extra_args`.
pub fn supports_auto_inject(protocol: agl::agents::Protocol) -> bool {
    matches!(protocol, agl::agents::Protocol::Claude | agl::agents::Protocol::Codex)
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
