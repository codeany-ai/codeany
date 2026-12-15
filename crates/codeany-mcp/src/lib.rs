//! `codeany mcp`: CodeAny as an MCP server on stdin/stdout, for an agent
//! (Claude Code, Codex, ChatGPT…) to manage scheduled tasks, threads, and
//! AGC-powered agent-to-agent private peer delegation (`list_peers`, `ask_peer`).
//!
//! With `--tasks-only [--with-peers] [--thread <id>] [--from <agent>]`, exposes
//! session-scoped scheduled-task and peer-messaging tools (automatically
//! injected into CodeAny's local Claude and Codex sessions).

use std::io::{BufRead as _, Write as _};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use codeany_cli::{
    agents_cli, browser_cli, computer_cli, connector_cli, fs_cli,
    peer_ops::{self, PeerContext},
    ssh_cli, status_cli, task_cli, term_cli,
    thread_cli::{self, Start},
};

const PROTOCOL: &str = "2025-06-18";
/// How long a tool waits for a reply before handing back the thread's id.
const WAIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
struct RemoteWorkspaceOpts {
    device: String,
    cwd: String,
    grant: String,
    access: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Options {
    tasks_only: bool,
    with_peers: bool,
    with_connectors: bool,
    with_browser: bool,
    with_computer: bool,
    remote_workspace: Option<RemoteWorkspaceOpts>,
    domains: Option<Vec<String>>,
    thread: Option<u64>,
    from_agent: Option<String>,
    depth: u32,
    call_chain: Vec<String>,
}

impl Options {
    fn includes_domain(&self, domain: &str) -> bool {
        if let Some(list) = &self.domains {
            return list.iter().any(|d| d == "all" || d == domain);
        }
        if self.tasks_only {
            return match domain {
                "tasks" => true,
                "peers" => self.with_peers,
                "connectors" => self.with_connectors,
                "browser" => self.with_browser,
                "computer" => self.with_computer,
                _ => false,
            };
        }
        true
    }
}

struct ToolOutput {
    text: String,
    images: Vec<(String, String)>,
}

impl ToolOutput {
    fn text(s: impl Into<String>) -> Self {
        Self { text: s.into(), images: Vec::new() }
    }

    fn to_mcp_content(self) -> Vec<Value> {
        let mut content = Vec::new();
        if !self.text.is_empty() {
            content.push(json!({ "type": "text", "text": self.text }));
        }
        for (mime, data) in self.images {
            content.push(json!({
                "type": "image",
                "data": data,
                "mimeType": mime,
            }));
        }
        if content.is_empty() {
            content.push(json!({ "type": "text", "text": "ok" }));
        }
        content
    }
}

fn parse_options(args: &[String]) -> Options {
    let mut opts = Options {
        tasks_only: false,
        with_peers: false,
        with_connectors: false,
        with_browser: false,
        with_computer: false,
        remote_workspace: None,
        domains: None,
        thread: std::env::var("CODEANY_THREAD").ok().and_then(|v| v.parse().ok()),
        from_agent: std::env::var("AGC_FROM_AGENT").ok().filter(|v| !v.trim().is_empty()),
        depth: std::env::var("AGC_DELEGATION_DEPTH").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
        call_chain: std::env::var("AGC_CALL_CHAIN")
            .ok()
            .map(|v| v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect())
            .unwrap_or_default(),
    };
    let mut rw_mode = false;
    let mut rw_device = String::new();
    let mut rw_cwd = String::new();
    let mut rw_grant = String::new();
    let mut rw_access = "full".to_string();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--remote-workspace" {
            rw_mode = true;
        } else if arg == "--device" {
            if let Some(v) = it.next() {
                rw_device = v.clone();
            }
        } else if let Some(v) = arg.strip_prefix("--device=") {
            rw_device = v.to_string();
        } else if arg == "--cwd" {
            if let Some(v) = it.next() {
                rw_cwd = v.clone();
            }
        } else if let Some(v) = arg.strip_prefix("--cwd=") {
            rw_cwd = v.to_string();
        } else if arg == "--grant" {
            if let Some(v) = it.next() {
                rw_grant = v.clone();
            }
        } else if let Some(v) = arg.strip_prefix("--grant=") {
            rw_grant = v.to_string();
        } else if arg == "--access" {
            if let Some(v) = it.next() {
                rw_access = v.clone();
            }
        } else if let Some(v) = arg.strip_prefix("--access=") {
            rw_access = v.to_string();
        } else if arg == "--tasks-only" {
            opts.tasks_only = true;
        } else if arg == "--with-peers" {
            opts.with_peers = true;
        } else if arg == "--with-connectors" {
            opts.with_connectors = true;
        } else if arg == "--with-browser" {
            opts.with_browser = true;
        } else if arg == "--with-computer" {
            opts.with_computer = true;
        } else if arg == "--domains" {
            if let Some(v) = it.next() {
                let parsed: Vec<String> = v
                    .split(',')
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect();
                if !parsed.is_empty() {
                    opts.domains = Some(parsed);
                }
            }
        } else if let Some(v) = arg.strip_prefix("--domains=") {
            let parsed: Vec<String> = v
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect();
            if !parsed.is_empty() {
                opts.domains = Some(parsed);
            }
        } else if arg == "--thread" {
            if let Some(v) = it.next().and_then(|v| v.parse().ok()) {
                opts.thread = Some(v);
            }
        } else if let Some(v) = arg.strip_prefix("--thread=") {
            if let Ok(v) = v.parse() {
                opts.thread = Some(v);
            }
        } else if arg == "--from" {
            if let Some(v) = it.next().filter(|v| !v.trim().is_empty()) {
                opts.from_agent = Some(v.clone());
            }
        } else if let Some(v) = arg.strip_prefix("--from=") {
            if !v.trim().is_empty() {
                opts.from_agent = Some(v.to_string());
            }
        }
    }
    if rw_mode && !rw_device.is_empty() && !rw_grant.is_empty() {
        opts.remote_workspace = Some(RemoteWorkspaceOpts {
            device: rw_device,
            cwd: rw_cwd,
            grant: rw_grant,
            access: rw_access,
        });
    }
    opts
}

mod workspace_logs;

pub use codeany_core::mcp_launch::{build_session_extra_args, session_extra_args, supports_auto_inject};

/// Serve until stdin closes; the exit code.
pub fn run(args: &[String]) -> i32 {
    let opts = parse_options(args);
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            let _ = write_packet(&json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "parse error" } }));
            continue;
        };
        // Notifications are not answered.
        let Some(id) = request.get("id").cloned() else { continue };
        let reply = match answer(request["method"].as_str().unwrap_or(""), &request["params"], &opts) {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(err) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("{err:#}") } }),
        };
        if write_packet(&reply).is_err() {
            break;
        }
    }
    0
}

fn write_packet(packet: &Value) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{packet}")?;
    stdout.flush()
}

fn answer(method: &str, params: &Value, opts: &Options) -> Result<Value> {
    match method {
        "initialize" => {
            let tz = codeany_core::tasks::local_timezone();
            let automation_only = opts.domains.as_ref().is_some_and(|d| {
                !d.is_empty() && d.iter().all(|item| matches!(item.as_str(), "browser" | "computer"))
            });
            let (name, instructions) = if let Some(rw) = &opts.remote_workspace {
                (
                    "codeany-workspace",
                    format!(
                        "Scoped remote workspace tools bound to `{}` on the project device. \
                         Use the workspace tools for project files and commands. For background jobs use the workspace TaskList, TaskOutput and TaskStop tools. \
                         Relative paths resolve automatically inside `{}`.",
                        rw.cwd, rw.cwd
                    ),
                )
            } else if automation_only {
                (
                    "codeany-automation",
                    "CodeAny built-in Browser Use and macOS Computer Use tools. Go straight to the action without status/permissions checks, prefer `action: \"steps\"` to batch sequential interactions in one call, and set `screenshot: false` when the accessibility tree already contains all needed information.".to_string(),
                )
            } else if opts.tasks_only && opts.with_peers {
                (
                    "codeany-tasks",
                    format!(
                        "Manage CodeAny scheduled tasks and privately collaborate with other local agents or bots via AGC. \
                         Use `list_peers` to see available agents (such as codex, claude) and bots, and `ask_peer` to privately \
                         delegate a focused query or subtask (e.g. drawing a diagram, specialist review) to another agent and get its reply back. \
                         Use create_scheduled_task, list_scheduled_tasks, update_scheduled_task, and delete_scheduled_task for schedules \
                         (local timezone: {tz}, minimum repeat interval: 5m)."
                    ),
                )
            } else if opts.tasks_only {
                (
                    "codeany-tasks",
                    format!(
                        "Manage CodeAny scheduled tasks (reminders, recurring checks, one-time scheduled runs). \
                         Use create_scheduled_task, list_scheduled_tasks, update_scheduled_task, and delete_scheduled_task. \
                         Tasks created here default to triggering in the current chat/thread. \
                         This device's local timezone is {tz}. Minimum repeat interval is 5m."
                    ),
                )
            } else {
                (
                    "codeany",
                    format!(
                        "CodeAny runs coding agents, AGC peer delegation, and scheduled tasks on the user's devices. \
                         Use `list_peers` and `ask_peer` to privately consult or delegate subtasks to another agent or bot (e.g. codex, claude). \
                         Start a thread on a device with start_thread (it waits for the agent's reply), continue it with send_message, and \
                         read it with get_thread. Manage reminders and scheduled tasks with create_scheduled_task, \
                         list_scheduled_tasks, update_scheduled_task, and delete_scheduled_task (local timezone: {tz}). \
                         Leave `device` out for this machine; list_devices names the others."
                    ),
                )
            };
            let mut instructions = instructions;
            if connectors_available(opts) {
                instructions.push_str(
                    " Connany connectors are enabled: use list_connectors, connect_connector, wait_for_connector, \
                     search_connector_tools, describe_connector_tool, call_connector_read_tool, and call_connector_write_tool \
                     to connect third-party accounts in chat and invoke their tools (confirm with the user before write tools).",
                );
            }
            Ok(json!({
                "protocolVersion": match params["protocolVersion"].as_str() { Some(version @ ("2024-11-05" | "2025-03-26" | "2025-06-18")) => version, _ => PROTOCOL },
                "capabilities": if opts.remote_workspace.is_some() { json!({"tools": {}, "logging": {}}) } else { json!({"tools": {}}) },
                "serverInfo": { "name": name, "version": env!("CARGO_PKG_VERSION") },
                "instructions": instructions,
            }))
        }
        "logging/setLevel" if opts.remote_workspace.is_some() => workspace_logs::set_level(params),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools(opts) })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let args = &params["arguments"];
            // A tool that fails says so in its result, for the agent to read.
            Ok(match call_tool(name, args, opts) {
                Ok(out) => json!({ "content": out.to_mcp_content() }),
                Err(err) => json!({ "content": [{ "type": "text", "text": format!("{err:#}") }], "isError": true }),
            })
        }
        other => Err(anyhow!("unknown method {other}")),
    }
}

fn task_tools(include_device: bool) -> Vec<Value> {
    let device = json!({ "type": "string", "description": "The device to use, by name (see list_devices); leave out for this machine." });
    let schedule_kind = json!({
        "type": "string",
        "enum": ["every", "cron", "at"],
        "description": "Schedule type: 'every' for a fixed interval (e.g. '5m', '30m', '2h'; minimum '5m'), 'cron' for a 5-field cron expression (e.g. '0 9 * * 1-5'), or 'at' for a one-time run."
    });
    let schedule_expr = json!({
        "type": "string",
        "description": "Schedule expression matching schedule_kind: Go duration for 'every' ('5m', '1h30m'), 5-field cron for 'cron' ('0 9 * * *'), or RFC 3339 / local 'YYYY-MM-DD HH:MM' for 'at'."
    });
    let timezone = json!({
        "type": "string",
        "description": "Optional IANA timezone for 'cron' schedules (e.g. 'Asia/Shanghai'). Defaults to this device's local timezone."
    });

    let mut list_props = json!({
        "all": { "type": "boolean", "description": "If true, list all scheduled tasks on this device instead of only tasks bound to the current chat/thread." }
    });
    let mut create_props = json!({
        "title": { "type": "string", "description": "Short human-readable task title (e.g. '喝水提醒' or 'Daily standup summary')." },
        "prompt": { "type": "string", "description": "The prompt sent to the agent each time the schedule fires. Write what should happen at trigger time (e.g. '提醒用户喝水'), not the user's request to create the task." },
        "schedule_kind": schedule_kind,
        "schedule_expr": schedule_expr,
        "timezone": timezone,
        "enabled": { "type": "boolean", "description": "Whether the task is active immediately. Default true." },
        "fresh": { "type": "boolean", "description": "Start a fresh session/topic on each run instead of continuing prior context. Defaults to true for bot chats, false for threads." }
    });
    let mut update_props = json!({
        "id": { "type": "string", "description": "The scheduled task's id (from list_scheduled_tasks or create_scheduled_task)." },
        "title": { "type": "string", "description": "New task title." },
        "prompt": { "type": "string", "description": "New prompt sent when the schedule triggers." },
        "schedule_kind": schedule_kind,
        "schedule_expr": schedule_expr,
        "timezone": timezone,
        "enabled": { "type": "boolean", "description": "Enable (true) or pause (false) the task." },
        "fresh": { "type": "boolean", "description": "Whether each run starts a fresh session/topic." }
    });
    let mut delete_props = json!({
        "id": { "type": "string", "description": "The scheduled task's id to delete." }
    });

    if include_device {
        list_props["device"] = device.clone();
        create_props["device"] = device.clone();
        create_props["project"] = json!({ "type": "string", "description": "Working folder when creating a standalone task (no bound thread)." });
        create_props["agent"] = json!({ "type": "string", "description": "Agent id (claude, codex, …) for standalone tasks." });
        create_props["model"] = json!({ "type": "string" });
        create_props["access"] = json!({ "type": "string", "enum": ["full", "edit", "ask", "read_only"] });
        update_props["device"] = device.clone();
        delete_props["device"] = device;
    }

    let out = vec![
        json!({
            "name": "list_scheduled_tasks",
            "description": "List CodeAny scheduled tasks (id, title, prompt, schedule, next run time, status).",
            "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "properties": list_props },
        }),
        json!({
            "name": "create_scheduled_task",
            "description": "Create a CodeAny scheduled task that automatically triggers on a schedule (interval, cron, or one-time). Defaults to triggering in the current chat/bot/thread.",
            "inputSchema": {
                "type": "object",
                "required": ["title", "prompt", "schedule_kind", "schedule_expr"],
                "properties": create_props,
            },
        }),
        json!({
            "name": "update_scheduled_task",
            "description": "Update an existing CodeAny scheduled task by id (change title, prompt, schedule, or pause/resume with enabled).",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": update_props,
            },
        }),
        json!({
            "name": "delete_scheduled_task",
            "description": "Delete a CodeAny scheduled task permanently by id.",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": delete_props,
            },
        }),
    ];
    let mut out = out;
    if include_device {
        out.push(json!({
            "name": "run_scheduled_task",
            "description": "Trigger an existing CodeAny scheduled task immediately by id.",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": {
                    "id": { "type": "string", "description": "The scheduled task's id to run now." },
                    "device": { "type": "string", "description": "The device to use, by name (see list_devices); leave out for this machine." },
                },
            },
        }));
    }
    out
}

fn peer_tools() -> Vec<Value> {
    let access_enum = json!({
        "type": "string",
        "enum": ["full", "edit", "ask", "read_only"],
        "description": "Permission mode for the bot's agent session (default 'edit')."
    });
    vec![
        json!({
            "name": "list_peers",
            "description": "List available local agents (e.g. claude, codex, antigravity) and CodeAny bots that you can privately consult or delegate tasks to via `ask_peer`.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "properties": {} },
        }),
        json!({
            "name": "ask_peer",
            "description": "Privately send a query or subtask to another bot (by name/id) or local agent and wait for its reply. When the target is a bot, delivers directly into that bot's private chat and renders an interactive card here.",
            "inputSchema": {
                "type": "object",
                "required": ["target", "query"],
                "properties": {
                    "target": { "type": "string", "description": "Target bot name/id or agent id (see `list_peers`)." },
                    "query": { "type": "string", "description": "The specific question or subtask to send to the target peer." },
                    "context": { "type": "string", "description": "Optional background context to share with the target peer." },
                    "project": { "type": "string", "description": "Optional working folder path for raw agent targets." },
                    "wait": { "type": "boolean", "description": "Wait for the peer's reply and return it directly. Default true." }
                }
            },
        }),
        json!({
            "name": "create_bot",
            "description": "Create a new CodeAny bot with a name, description, optional standing instructions, and agent backend.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string", "description": "Display name of the new bot (e.g. '小美' or 'UI Designer')." },
                    "description": { "type": "string", "description": "One-line summary of what this bot is for." },
                    "instructions": { "type": "string", "description": "Standing system instructions / persona for this bot." },
                    "agent": { "type": "string", "description": "Agent backend id (e.g. 'codex', 'claude', 'antigravity'). Omit to auto-pick an available local agent." },
                    "model": { "type": "string", "description": "Optional model id." },
                    "access": access_enum,
                    "avatar": { "type": "string", "description": "Optional emoji or mascot avatar. Omit to auto-pick a mascot." }
                }
            },
        }),
        json!({
            "name": "update_bot",
            "description": "Edit an existing CodeAny bot's name, description, instructions, agent, model, access, or avatar.",
            "inputSchema": {
                "type": "object",
                "required": ["bot"],
                "properties": {
                    "bot": { "type": "string", "description": "Target bot's id or current name (see `list_peers`)." },
                    "name": { "type": "string", "description": "New display name." },
                    "description": { "type": "string", "description": "New one-line description." },
                    "instructions": { "type": "string", "description": "New standing instructions / persona." },
                    "agent": { "type": "string", "description": "New agent backend id." },
                    "model": { "type": "string", "description": "New model id." },
                    "access": access_enum,
                    "avatar": { "type": "string", "description": "New emoji or mascot avatar." }
                }
            },
        }),
        json!({
            "name": "delete_bot",
            "description": "Permanently delete a CodeAny bot by id or name. Only call when the user explicitly asks to delete a bot.",
            "inputSchema": {
                "type": "object",
                "required": ["bot"],
                "properties": {
                    "bot": { "type": "string", "description": "Target bot's id or name." }
                }
            },
        }),
        json!({
            "name": "list_groups",
            "description": "List all CodeAny bot group chats (id, name, description, members, lead, rules).",
            "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "properties": {} },
        }),
        json!({
            "name": "create_group",
            "description": "Create a new multi-bot group chat with 2 to 6 bots.",
            "inputSchema": {
                "type": "object",
                "required": ["name", "bots"],
                "properties": {
                    "name": { "type": "string", "description": "Group chat name." },
                    "bots": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of 2–6 bot names or ids to include."
                    },
                    "description": { "type": "string", "description": "One-line summary of the group." },
                    "rules": { "type": "string", "description": "Optional group collaboration rules." },
                    "lead": { "type": "string", "description": "Optional lead bot name or id (defaults to the first bot)." },
                    "folder": { "type": "string", "description": "Optional existing project or local folder path for the group's shared working directory." }
                }
            },
        }),
        json!({
            "name": "add_bot_to_group",
            "description": "Add an existing bot into a group chat. If `group` is omitted while inside a group chat, adds the bot to the current group.",
            "inputSchema": {
                "type": "object",
                "required": ["bot"],
                "properties": {
                    "bot": { "type": "string", "description": "Bot name or id to add." },
                    "group": { "type": "string", "description": "Group name or id. Omit to target the current group chat." }
                }
            },
        }),
        json!({
            "name": "remove_bot_from_group",
            "description": "Remove a bot from a group chat (a group must keep at least 2 bots). Omit `group` to target the current group chat.",
            "inputSchema": {
                "type": "object",
                "required": ["bot"],
                "properties": {
                    "bot": { "type": "string", "description": "Bot name or id to remove." },
                    "group": { "type": "string", "description": "Group name or id. Omit to target the current group chat." }
                }
            },
        }),
        json!({
            "name": "update_group",
            "description": "Update a group chat's name, description, rules, working folder, or designated lead bot. Omit `group` to target the current group chat.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "group": { "type": "string", "description": "Group name or id. Omit to target the current group chat." },
                    "name": { "type": "string", "description": "New group name." },
                    "description": { "type": "string", "description": "New group description." },
                    "rules": { "type": "string", "description": "New group rules." },
                    "lead": { "type": "string", "description": "New lead bot name or id (must be a member of the group)." },
                    "folder": { "type": "string", "description": "New shared working folder path (pass empty string to reset to the group's own folder)." }
                }
            },
        }),
    ]
}

fn connector_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "list_connectors",
            "title": "List connectors",
            "description": "List the third-party services available through Connany and the accounts already connected (with connection ids, status, and needs_access). Call this first.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "connect_connector",
            "title": "Connect a connector account",
            "description": "Start a Connany OAuth authorization session for a connector (or reconnect an expired connection). CodeAny automatically renders an interactive Connect button card in the chat; tell the user to click the button below (no need to paste the raw URL) and immediately call wait_for_connector.",
            "inputSchema": {
                "type": "object",
                "required": ["connector"],
                "properties": {
                    "connector": { "type": "string", "description": "Connector name from list_connectors (e.g. 'notion', 'linear', 'github', 'gmail')." },
                    "connection_id": { "type": "string", "description": "Optional existing connection_id to reconnect instead of adding a new account." },
                },
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false },
        }),
        json!({
            "name": "wait_for_connector",
            "title": "Wait for connector authorization",
            "description": "Wait until the user finishes authorizing in the browser (up to ~45s per call). Returns the connected account (and add_url if extra resource access is needed); if still pending, call it again.",
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "session_id": { "type": "string", "description": "session_id returned by connect_connector." },
                    "connector": { "type": "string", "description": "Connector name returned by connect_connector." },
                },
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "search_connector_tools",
            "title": "Search connector tools",
            "description": "Search tools available on the user's connected Connany accounts by keywords (English works best). Returns tool names, read_only flags, and short descriptions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Keywords, e.g. 'issues list' or 'search messages'." },
                    "connector": { "type": "string", "description": "Optional connector name filter." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 20 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                },
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "describe_connector_tool",
            "title": "Describe a connector tool",
            "description": "Return the full description, input_schema, read_only status, and connected accounts for one connector tool. Call before invoking a tool for the first time.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string", "description": "Tool name from search_connector_tools, e.g. 'notion.notion-search'." },
                    "connection_id": { "type": "string", "description": "Optional connection_id when several accounts are connected." },
                },
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "call_connector_read_tool",
            "title": "Call a read-only connector tool",
            "description": "Call a read-only tool (read_only: true) on a connected Connany account and return its result.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string", "description": "Tool name from search_connector_tools." },
                    "arguments": { "type": "object", "description": "Arguments matching the tool's input_schema.", "additionalProperties": true },
                    "connection_id": { "type": "string", "description": "Required only when several accounts of the same connector are connected." },
                },
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": true },
        }),
        json!({
            "name": "call_connector_write_tool",
            "title": "Call a write connector tool",
            "description": "Call a connector tool that creates, updates, or deletes data (read_only: false). Only use for changes the user explicitly asked for, and confirm details with the user first.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string", "description": "Tool name from search_connector_tools." },
                    "arguments": { "type": "object", "description": "Arguments matching the tool's input_schema.", "additionalProperties": true },
                    "connection_id": { "type": "string", "description": "Required only when several accounts of the same connector are connected." },
                },
                "additionalProperties": false,
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "openWorldHint": true },
        }),
    ]
}

fn connectors_available(opts: &Options) -> bool {
    if opts.domains.is_some() {
        return opts.includes_domain("connectors");
    }
    opts.with_connectors || (!opts.tasks_only && codeany_core::connany::is_enabled())
}

fn fs_tools() -> Vec<Value> {
    let device = json!({ "type": "string", "description": "Target device name; leave out for this machine." });
    vec![json!({
        "name": "codeany_fs",
        "description": "Local or cross-device file operations on any connected CodeAny device (ls, stat, read, write, edit, search, mkdir, rm).",
        "inputSchema": {
            "type": "object",
            "required": ["action", "path"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["ls", "stat", "read", "write", "edit", "search", "mkdir", "rm"],
                    "description": "File operation to perform."
                },
                "path": { "type": "string", "description": "File or directory path (supports ~/...)." },
                "device": device,
                "offset": { "type": "integer", "description": "Start line (1-based) for read." },
                "limit": { "type": "integer", "description": "Max lines for read, or max matches for search." },
                "content": { "type": "string", "description": "File contents for write." },
                "append": { "type": "boolean", "description": "Append instead of overwrite for write." },
                "old": { "type": "string", "description": "Exact target text to replace for edit." },
                "new": { "type": "string", "description": "Replacement text for edit." },
                "all": { "type": "boolean", "description": "Replace all occurrences for edit." },
                "pattern": { "type": "string", "description": "Substring or regex pattern for search." },
                "regex": { "type": "boolean", "description": "Treat pattern as regex for search." },
                "recursive": { "type": "boolean", "description": "Recursive deletion for rm." }
            }
        }
    })]
}

fn term_tools() -> Vec<Value> {
    let device = json!({ "type": "string", "description": "Target device name; leave out for this machine." });
    vec![json!({
        "name": "codeany_term",
        "description": "Manage persistent CodeAny PTY terminals on this machine or a remote device (list, new, send, read, close).",
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": { "type": "string", "enum": ["list", "new", "send", "read", "close"] },
                "device": device,
                "id": { "type": "string", "description": "Terminal id (for send, read, close)." },
                "cwd": { "type": "string", "description": "Working directory for new terminal." },
                "name": { "type": "string", "description": "Display name for new terminal." },
                "text": { "type": "string", "description": "Input text to send (for send)." },
                "newline": { "type": "boolean", "description": "Append newline when sending (default true)." },
                "tail": { "type": "integer", "description": "Number of recent lines to read (default 120)." }
            }
        }
    })]
}

fn device_admin_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "codeany_ssh",
            "description": "Manage CodeAny SSH servers (list, add, test, remove, share).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["list", "add", "test", "remove", "share"] },
                    "id": { "type": "string", "description": "Server id (for remove, share, or editing)." },
                    "name": { "type": "string", "description": "Display name for add." },
                    "host": { "type": "string", "description": "SSH hostname or IP for add/test." },
                    "user": { "type": "string", "description": "SSH username." },
                    "port": { "type": "integer", "description": "SSH port (default 22)." },
                    "identity_file": { "type": "string", "description": "Path to SSH private key." },
                    "password": { "type": "string", "description": "SSH password (for password auth)." }
                }
            }
        }),
        json!({
            "name": "codeany_device_admin",
            "description": "Administer paired CodeAny devices (state, list, rename, revoke, unpair, measure, invite, accept, decline, update_remote).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["state", "list", "rename", "revoke", "unpair", "measure", "invite", "accept", "decline", "update_remote"]
                    },
                    "id": { "type": "string", "description": "Device id (for rename, revoke, update_remote)." },
                    "name": { "type": "string", "description": "New device name (for rename)." },
                    "public_key": { "type": "string", "description": "Peer public key (for unpair, accept, decline)." },
                    "machine": { "type": "string", "description": "Target machine id (for update_remote)." }
                }
            }
        }),
    ]
}

fn workspace_thread_admin_tools() -> Vec<Value> {
    let device = json!({ "type": "string", "description": "Target device name; leave out for this machine." });
    vec![
        json!({
            "name": "codeany_workspace",
            "description": "Manage workspaces and project folders on a CodeAny device (list, create, rename, delete, add_project, remove_project, git_project).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "create", "rename", "delete", "add_project", "remove_project", "git_project"]
                    },
                    "device": device,
                    "id": { "type": "string", "description": "Workspace id or title (for rename, delete)." },
                    "title": { "type": "string", "description": "Workspace title (for create, rename)." },
                    "workspace": { "type": "string", "description": "Workspace id or title (for add_project, remove_project)." },
                    "path": { "type": "string", "description": "Project directory path (for add_project, remove_project, git_project)." }
                }
            }
        }),
        json!({
            "name": "codeany_thread_admin",
            "description": "Approve pending tool requests, reconfigure a thread's model/effort/access/title, or delete a thread.",
            "inputSchema": {
                "type": "object",
                "required": ["action", "thread_id"],
                "properties": {
                    "action": { "type": "string", "enum": ["approve", "configure", "delete"] },
                    "thread_id": { "type": "integer", "description": "Target thread id." },
                    "device": device,
                    "request_id": { "type": "string", "description": "Approval request_id (for approve)." },
                    "decision": { "type": "string", "enum": ["allow", "allow_session", "deny"], "description": "Approval decision (for approve)." },
                    "model": { "type": "string", "description": "Model id (for configure)." },
                    "effort": { "type": "string", "description": "Reasoning effort level (for configure)." },
                    "access": { "type": "string", "enum": ["full", "edit", "ask", "read_only"], "description": "Access level (for configure)." },
                    "title": { "type": "string", "description": "New thread title (for configure)." }
                }
            }
        }),
    ]
}

fn bot_admin_tools() -> Vec<Value> {
    let device = json!({ "type": "string", "description": "Target device name; leave out for this machine." });
    vec![json!({
        "name": "codeany_bot_admin",
        "description": "Inspect or message CodeAny bots and groups, read/update bot memory, or stop a group chat.",
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["show", "say", "memory_get", "memory_set", "group_show", "group_say", "group_stop"]
                },
                "device": device,
                "bot": { "type": "string", "description": "Bot name or id (for show, say, memory_get, memory_set)." },
                "group": { "type": "string", "description": "Group name or id (for group_show, group_say, group_stop)." },
                "message": { "type": "string", "description": "Message to send (for say, group_say)." },
                "content": { "type": "string", "description": "Memory markdown content (for memory_set)." }
            }
        }
    })]
}

fn agent_tools() -> Vec<Value> {
    let device = json!({ "type": "string", "description": "Target device name; leave out for this machine." });
    vec![json!({
        "name": "codeany_agents",
        "description": "Inspect installed coding agents, available models, test an agent backend, or fetch token usage.",
        "annotations": { "readOnlyHint": true },
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": { "type": "string", "enum": ["list", "models", "test", "usage"] },
                "device": device,
                "agent": { "type": "string", "description": "Agent id (e.g. 'claude', 'codex', 'antigravity') for models/test." },
                "force": { "type": "boolean", "description": "Force refresh usage snapshot." }
            }
        }
    })]
}

fn browser_tools() -> Vec<Value> {
    let device = json!({ "type": "string", "description": "Target device name; leave out for this machine." });
    vec![json!({
        "name": "codeany_browser",
        "description": "Control a browser on this machine or a remote CodeAny device (uses the user's real Chrome via CodeAny Browser Extension when connected, or falls back to headless Chromium CDP). Returns numbered element snapshots [n] and inline screenshots.",
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["status", "tabs", "open", "navigate", "snapshot", "read", "click", "type", "key", "scroll", "select", "wait", "screenshot", "eval", "steps", "close", "stop", "install_host", "allow_site", "revoke_site"],
                    "description": "Browser operation to perform. Use 'steps' to batch multiple actions (e.g. open + wait + click/type + read) in a single call."
                },
                "device": device,
                "session": { "type": "string", "description": "Optional automation session id (e.g. 'thread:<id>')." },
                "mode": { "type": "string", "enum": ["auto", "user", "headless"], "description": "Default 'auto' (user extension if connected, else headless Chromium)." },
                "tab_id": { "type": "integer", "description": "Target tab id from tabs/open (optional; defaults to the active/latest tab in the session)." },
                "url": { "type": "string", "description": "URL for open/navigate, or origin for allow_site/revoke_site." },
                "element": { "type": "integer", "description": "Numbered element [n] from snapshot for click/type/select." },
                "x": { "type": "number", "description": "Pixel X coordinate for click." },
                "y": { "type": "number", "description": "Pixel Y coordinate for click." },
                "text": { "type": "string", "description": "Text to type, or text to wait for." },
                "key": { "type": "string", "description": "Key name for key action (e.g. 'Enter', 'Escape', 'Tab')." },
                "value": { "type": "string", "description": "Option value/label for select." },
                "direction": { "type": "string", "enum": ["up", "down"], "description": "Scroll direction." },
                "amount": { "type": "number", "description": "Scroll pixels." },
                "offset": { "type": "integer", "description": "Character offset for read." },
                "ms": { "type": "integer", "description": "Wait duration in milliseconds." },
                "expression": { "type": "string", "description": "JavaScript expression for eval (headless mode)." },
                "steps": { "type": "array", "items": { "type": "object" }, "description": "Sequence of browser actions for 'steps', e.g. [{\"action\":\"open\",\"url\":\"https://...\"},{\"action\":\"wait\",\"ms\":1500},{\"action\":\"read\"}]." },
                "screenshot": { "type": "boolean", "description": "Attach an inline screenshot alongside the snapshot." },
                "clear": { "type": "boolean", "description": "Clear input field before typing." },
                "submit": { "type": "boolean", "description": "Press Enter after typing." },
                "extension_ids": { "type": "array", "items": { "type": "string" }, "description": "Extra Chrome extension IDs for install_host." }
            }
        }
    })]
}

fn computer_tools() -> Vec<Value> {
    let device = json!({ "type": "string", "description": "Target macOS device name; leave out for this machine." });
    vec![json!({
        "name": "codeany_computer",
        "description": "macOS Computer Use: inspect running apps, read window accessibility trees [n] with inline screenshots, and click/type/key/scroll/drag/set_value/steps in apps (backed by agl __computer with per-app approvals).",
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["permissions", "apps", "state", "open", "click", "type", "key", "scroll", "drag", "set_value", "ax_action", "steps", "stop", "reset", "enable", "disable", "allow_app", "revoke_app"],
                    "description": "Computer Use operation to perform."
                },
                "device": device,
                "session": { "type": "string", "description": "Optional automation session id (e.g. 'thread:<id>')." },
                "request": { "type": "boolean", "description": "For permissions: prompt macOS Accessibility / Screen Recording dialog." },
                "app": { "type": "string", "description": "Target app name or bundle_id (from apps)." },
                "window": { "description": "Optional window id or title." },
                "element": { "type": "integer", "description": "Element [n] from state." },
                "x": { "type": "number" },
                "y": { "type": "number" },
                "from_x": { "type": "number" },
                "from_y": { "type": "number" },
                "to_x": { "type": "number" },
                "to_y": { "type": "number" },
                "text": { "type": "string" },
                "key": { "type": "string" },
                "value": { "type": "string" },
                "ax_action": { "type": "string", "description": "Accessibility action name for ax_action." },
                "state_id": { "type": "string", "description": "State token from previous state/action for stale-state safety." },
                "direction": { "type": "string", "enum": ["up", "down", "left", "right"] },
                "amount": { "type": "number" },
                "steps": { "type": "array", "items": { "type": "object" }, "description": "Batch steps for steps action (supports click, type, key, scroll, set_value, action, wait)." },
                "double": { "type": "boolean", "description": "Double-click (sets count=2)." },
                "count": { "type": "integer", "description": "Click count (1-3)." },
                "button": { "type": "string", "enum": ["left", "right", "middle"] },
                "foreground": { "type": "boolean" },
                "screenshot": { "type": "boolean", "description": "Set false to skip screenshot capture and return only the accessibility tree." },
                "clear": { "type": "boolean", "description": "Select all and clear existing text before typing." },
                "submit": { "type": "boolean" }
            }
        }
    })]
}

fn skills_tools() -> Vec<Value> {
    vec![json!({
        "name": "codeany_skills",
        "description": "Inspect built-in CodeAny skills documentation, check daemon status, or run diagnostics.",
        "annotations": { "readOnlyHint": true },
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": { "type": "string", "enum": ["list", "show", "status", "doctor"] },
                "topic": { "type": "string", "description": "Skill reference topic for show (e.g. 'devices-ssh', 'threads-projects', 'bots-groups', 'tasks-connectors', 'terminal-fs', 'browser-computer'). Omit for SKILL.md." }
            }
        }
    })]
}

fn remote_workspace_tools(
    rw: &RemoteWorkspaceOpts,
    with_browser: bool,
    with_computer: bool,
) -> Vec<Value> {
    let read_only = rw.access == "read_only";
    let mut list = vec![
        json!({
            "name": "Read",
            "description": format!("Read a file (UTF-8 text or image) inside `{}` on the project device. Relative paths resolve inside the project directory.", rw.cwd),
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "required": ["file_path"],
                "properties": {
                    "file_path": { "type": "string", "description": "Relative or absolute path within the project directory." },
                    "offset": { "type": "integer", "minimum": 1, "description": "1-based start line for text files." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 10000, "description": "Maximum number of lines to read." }
                }
            }
        }),
        json!({
            "name": "Glob",
            "description": format!("Find files matching a glob pattern (e.g. `**/*.rs`, `src/*.ts`) inside `{}` on the project device, sorted by modification time.", rw.cwd),
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "required": ["pattern"],
                "properties": {
                    "pattern": { "type": "string", "description": "Glob pattern to match." },
                    "path": { "type": "string", "description": "Optional subdirectory inside the project." },
                    "include_generated": { "type": "boolean", "description": "Also search directories normally skipped such as node_modules, dist, target and .git." },
                    "follow_symlinks": { "type": "boolean", "description": "Follow links to files and directories within the granted workspace." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 }
                }
            }
        }),
        json!({
            "name": "Grep",
            "description": format!("Search file contents by regex inside `{}` on the project device.", rw.cwd),
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "required": ["pattern"],
                "properties": {
                    "pattern": { "type": "string", "description": "Regular expression pattern to search for." },
                    "path": { "type": "string", "description": "File or directory inside the project." },
                    "glob": { "type": "string", "description": "Optional file glob filter (e.g. `*.rs`)." },
                    "type": { "type": "string", "description": "Ripgrep file type, e.g. rust, ts or py." },
                    "multiline": { "type": "boolean", "description": "Allow matches across lines, including dot matching newlines." },
                    "offset": { "type": "integer", "minimum": 0, "description": "Skip this many output lines before returning the next page." },
                    "-A": { "type": "integer", "minimum": 0, "maximum": 10 },
                    "-B": { "type": "integer", "minimum": 0, "maximum": 10 },
                    "-n": { "type": "boolean", "description": "Show line numbers in content mode (default true)." },
                    "-o": { "type": "boolean", "description": "Only print the matching text in content mode." },
                    "context": { "type": "integer", "minimum": 0, "maximum": 10, "description": "Alias for -C." },
                    "output_mode": { "type": "string", "enum": ["content", "files_with_matches", "count"] },
                    "-i": { "type": "boolean", "description": "Case-insensitive search." },
                    "-C": { "type": "integer", "minimum": 0, "maximum": 10, "description": "Context lines around matches." },
                    "head_limit": { "type": "integer", "minimum": 0, "description": "Page size (default 100). Zero requests the maximum transport page of 200 lines. Use offset to continue." }
                }
            }
        }),
    ];
    if !read_only {
        list.extend([
            json!({
                "name": "Edit",
                "description": format!("Replace an exact string in a file inside `{}` on the project device.", rw.cwd),
                "inputSchema": {
                    "type": "object",
                    "required": ["file_path", "old_string", "new_string"],
                    "properties": {
                        "file_path": { "type": "string" },
                        "old_string": { "type": "string" },
                        "new_string": { "type": "string" },
                        "replace_all": { "type": "boolean", "description": "Replace all occurrences instead of requiring a unique match." }
                    }
                }
            }),
            json!({
                "name": "Write",
                "description": format!("Create or overwrite a file inside `{}` on the project device (atomic write, creates parent dirs).", rw.cwd),
                "inputSchema": {
                    "type": "object",
                    "required": ["file_path", "content"],
                    "properties": {
                        "file_path": { "type": "string" },
                        "content": { "type": "string" }
                    }
                }
            }),
            json!({
                "name": "Bash",
                "description": format!("Run a shell command inside `{}` on the project device and return stdout, stderr, and exit code.", rw.cwd),
                "inputSchema": {
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": { "type": "string", "description": "Shell command to execute on the project device." },
                        "cwd": { "type": "string", "description": "Optional working subdirectory inside the project." },
                        "description": { "type": "string", "description": "Short task description." },
                        "background_on_timeout": { "type": "boolean", "description": "When the foreground timeout expires, keep this command running and return its task_id. Default false preserves foreground cancellation." },
                        "run_in_background": { "type": "boolean", "description": "Return a task_id immediately. Use TaskOutput to read output and TaskStop to cancel." },
                        "timeout": { "type": "integer", "minimum": 1000, "maximum": 1800000, "description": "Timeout in milliseconds. Foreground defaults to 120000, capped at 600000. Background defaults to 1800000." },
                        "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 1800000, "description": "Alias for timeout." }
                    }
                }
            }),
            json!({
                "name": "Monitor",
                "description": "Watch exactly one source on the project device: a command or a public WebSocket feed. Streams stdout/stderr via MCP logging notifications and notifies the originating thread when output is ready. TaskOutput can replay missed chunks.",
                "inputSchema": { "type": "object", "properties": {
                    "command": { "type": "string" },
                    "ws": {"type":"object","required":["url"],"properties":{
                        "url":{"type":"string","description":"Public ws:// or wss:// endpoint."},
                        "protocols":{"type":"array","items":{"type":"string"},"uniqueItems":true}
                    }},
                    "cwd": { "type": "string" },
                    "description": { "type": "string" },
                    "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 1800000 }
                }}
            }),
            json!({
                "name": "TaskList", "description": "List IDs, statuses and descriptions of retained background commands for this workspace session.",
                "inputSchema": { "type": "object", "properties": {} }
            }),
            json!({
                "name": "TaskOutput", "description": "Read a workspace task's status and stdout/stderr from byte offsets. Pass the returned offsets to continue without re-reading. Drain has_more even after completion.",
                "annotations": { "readOnlyHint": true },
                "inputSchema": { "type": "object", "required": ["task_id"], "properties": {
                    "task_id": { "type": "string" },
                    "stdout_offset": { "type": "integer", "minimum": 0 },
                    "stderr_offset": { "type": "integer", "minimum": 0 },
                    "limit": { "type": "integer", "minimum": 4, "maximum": 65536 },
                    "wait_ms": { "type": "integer", "minimum": 0, "maximum": 25000 }
                }}
            }),
            json!({
                "name": "TaskStop", "description": "Cancel a background command on the project device.",
                "inputSchema": { "type": "object", "required": ["task_id"], "properties": { "task_id": { "type": "string" } } }
            }),
        ]);
    }
    if with_browser {
        list.push(json!({
            "name": "Browser",
            "description": "Control the browser on the project device (open, snapshot, read, click, type, key, scroll, wait, steps, screenshot, close).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["status", "tabs", "open", "navigate", "snapshot", "read", "click", "type", "key", "scroll", "select", "wait", "screenshot", "eval", "steps", "close"] },
                    "mode": { "type": "string", "enum": ["auto", "user", "headless"] },
                    "tab_id": { "type": "integer" },
                    "url": { "type": "string" },
                    "element": { "type": "integer" },
                    "text": { "type": "string" },
                    "key": { "type": "string" },
                    "steps": { "type": "array", "items": { "type": "object" } },
                    "screenshot": { "type": "boolean" }
                }
            }
        }));
    }
    if with_computer {
        list.push(json!({
            "name": "Computer",
            "description": "macOS Computer Use on the project device (apps, state, open, click, type, key, scroll, drag, steps).",
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["apps", "state", "open", "click", "type", "key", "scroll", "drag", "set_value", "ax_action", "steps", "stop"] },
                    "app": { "type": "string" },
                    "element": { "type": "integer" },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "text": { "type": "string" },
                    "key": { "type": "string" },
                    "steps": { "type": "array", "items": { "type": "object" } },
                    "screenshot": { "type": "boolean" }
                }
            }
        }));
    }
    list
}

fn call_remote_workspace_tool(
    rw: &RemoteWorkspaceOpts,
    name: &str,
    args: &Value,
    with_browser: bool,
    with_computer: bool,
) -> Result<ToolOutput> {
    match name {
        "Read" | "Glob" | "Grep" | "Edit" | "Write" | "Bash" | "Monitor" | "TaskList" | "TaskOutput" | "TaskStop" => {}
        "Browser" if with_browser => {}
        "Computer" if with_computer => {}
        _ => anyhow::bail!("unknown remote workspace tool `{name}`"),
    }
    // An older project device ignores unknown arguments, which would silently
    // turn a background launch into a blocking command or return the wrong page.
    let extended = match name {
        "Bash" => args["run_in_background"] == true || args["background_on_timeout"] == true,
        "Glob" => args["include_generated"] == true || args["follow_symlinks"] == true,
        "Grep" => args["head_limit"].as_u64() == Some(0)
            || ["type", "multiline", "offset", "-A", "-B", "-n", "-o"].iter().any(|key| args.get(key).is_some()),
        "Monitor" | "TaskList" | "TaskOutput" | "TaskStop" => true,
        _ => false,
    };
    let reply = codeany_core::device_cli::call(
        Some(&rw.device),
        if extended { "workspace.tool_call.v2" } else { "workspace.tool_call" },
        json!({
            "grant": rw.grant,
            "tool": name,
            "arguments": args,
        }),
    ).map_err(|err| {
        if extended && format!("{err:#}").contains("unknown method") {
            err.context("update CodeAny on the project device to use extended workspace tools")
        } else { err }
    })?;
    if name == "Monitor" {
        let id = reply["task_id"].as_str().ok_or_else(|| anyhow!("project device returned no task ID"))?;
        workspace_logs::follow(rw.clone(), id.to_owned());
    }
    let text = reply["text"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| serde_json::to_string_pretty(&reply).unwrap_or_else(|_| reply.to_string()));
    let mut images = Vec::new();
    if let Some(arr) = reply["images"].as_array() {
        for item in arr {
            if let Some(data) = item["data"].as_str() {
                let mime = item["mime"].as_str().unwrap_or("image/png").to_string();
                images.push((mime, data.to_string()));
            }
        }
    }
    Ok(ToolOutput { text, images })
}

fn tools(opts: &Options) -> Value {
    if let Some(rw) = &opts.remote_workspace {
        return Value::Array(remote_workspace_tools(rw, opts.with_browser, opts.with_computer));
    }
    if opts.tasks_only && opts.domains.is_none() {
        let mut list = task_tools(false);
        if opts.with_peers {
            list.extend(peer_tools());
        }
        if opts.with_connectors {
            list.extend(connector_tools());
        }
        if opts.with_browser {
            list.extend(browser_tools());
        }
        if opts.with_computer {
            list.extend(computer_tools());
        }
        return Value::Array(list);
    }
    let device = json!({ "type": "string", "description": "The device to use, by name (see list_devices); leave out for this machine." });
    let thread = json!({ "type": "integer", "description": "The thread's id (see list_threads)." });
    let wait = json!({ "type": "boolean", "description": "Wait for the agent's reply (up to 10 minutes) and return it. Default true." });
    let mut all = Vec::new();
    if opts.includes_domain("devices") {
        all.push(json!({
            "name": "list_devices",
            "description": "The user's devices CodeAny can run agents on, and whether each can be reached now.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "properties": {} },
        }));
        all.extend(device_admin_tools());
    }
    if opts.includes_domain("threads") {
        all.extend(vec![
            json!({
                "name": "list_threads",
                "description": "The threads on a device: id, title, project, agent, and state (running, queued, background, idle).",
                "annotations": { "readOnlyHint": true },
                "inputSchema": { "type": "object", "properties": {
                    "device": device,
                    "all": { "type": "boolean", "description": "Include archived threads." },
                } },
            }),
            json!({
                "name": "start_thread",
                "description": "Start a thread: a coding agent on the device works on the prompt in the project folder.",
                "inputSchema": { "type": "object", "required": ["prompt"], "properties": {
                    "prompt": { "type": "string" },
                    "device": device,
                    "project": { "type": "string", "description": "The folder it works in, on that device. Default: a folder of its own." },
                    "workspace": { "type": "string", "description": "Optional workspace id or title." },
                    "agent": { "type": "string", "description": "claude, codex, … Default claude." },
                    "agent_device": { "type": "string", "description": "Optional separate device to run the coding agent on while keeping project files on `device` (Split Execution)." },
                    "model": { "type": "string" },
                    "effort": { "type": "string" },
                    "access": { "type": "string", "enum": ["full", "edit", "ask", "read_only"], "description": "What it may do without asking. Default full." },
                    "wait": wait,
                } },
            }),
            json!({
                "name": "send_message",
                "description": "Send a message to a thread, queued behind its running turn if any.",
                "inputSchema": { "type": "object", "required": ["thread_id", "message"], "properties": {
                    "thread_id": thread,
                    "message": { "type": "string" },
                    "device": device,
                    "wait": wait,
                } },
            }),
            json!({
                "name": "get_thread",
                "description": "A thread's transcript and state.",
                "annotations": { "readOnlyHint": true },
                "inputSchema": { "type": "object", "required": ["thread_id"], "properties": { "thread_id": thread, "device": device } },
            }),
            json!({
                "name": "wait_for_turn",
                "description": "Wait up to 10 minutes for a previously submitted turn, identified by the thread and turn IDs returned when wait was false.",
                "annotations": { "readOnlyHint": true },
                "inputSchema": { "type":"object", "required":["thread_id","turn_id"], "properties":{
                    "thread_id": thread,"turn_id":{"type":"string"},"device":device
                } },
            }),
            json!({
                "name": "stop_thread",
                "description": "Stop a thread's running turn.",
                "inputSchema": { "type": "object", "required": ["thread_id"], "properties": { "thread_id": thread, "device": device } },
            }),
            json!({
                "name": "list_workspaces",
                "description": "A device's workspaces and their project folders.",
                "annotations": { "readOnlyHint": true },
                "inputSchema": { "type": "object", "properties": { "device": device } },
            }),
        ]);
        all.extend(workspace_thread_admin_tools());
    }
    if opts.includes_domain("tasks") {
        all.extend(task_tools(!opts.tasks_only));
    }
    if opts.includes_domain("peers") {
        all.extend(peer_tools());
        if !opts.tasks_only || opts.domains.is_some() {
            all.extend(bot_admin_tools());
        }
    }
    if connectors_available(opts) {
        all.extend(connector_tools());
    }
    if opts.includes_domain("fs") {
        all.extend(fs_tools());
    }
    if opts.includes_domain("term") {
        all.extend(term_tools());
    }
    if opts.includes_domain("agents") {
        all.extend(agent_tools());
    }
    if opts.includes_domain("browser") {
        all.extend(browser_tools());
    }
    if opts.includes_domain("computer") {
        all.extend(computer_tools());
    }
    if opts.includes_domain("skills") {
        all.extend(skills_tools());
    }
    Value::Array(all)
}

fn call_tool(name: &str, args: &Value, opts: &Options) -> Result<ToolOutput> {
    if let Some(rw) = &opts.remote_workspace {
        return call_remote_workspace_tool(rw, name, args, opts.with_browser, opts.with_computer);
    }
    let device = if opts.tasks_only && opts.domains.is_none() {
        None
    } else {
        args["device"].as_str().filter(|d| !d.is_empty())
    };
    let req_str = |key: &str| -> Result<&str> {
        args[key]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| anyhow!("{key} is required"))
    };
    match name {
        "list_scheduled_tasks" if opts.includes_domain("tasks") => {
            let all = args["all"].as_bool().unwrap_or(false);
            let reply = task_cli::list(device, opts.thread, all)?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "create_scheduled_task" if opts.includes_domain("tasks") => {
            let mut params = args.as_object().cloned().unwrap_or_default();
            params.remove("device");
            if let Some(tid) = opts.thread {
                params.entry("thread".to_string()).or_insert_with(|| json!(tid));
            }
            let reply = task_cli::create(device, Value::Object(params))?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "update_scheduled_task" if opts.includes_domain("tasks") => {
            let mut params = args.as_object().cloned().unwrap_or_default();
            params.remove("device");
            if let Some(tid) = opts.thread {
                params.entry("thread".to_string()).or_insert_with(|| json!(tid));
            }
            let reply = task_cli::update(device, Value::Object(params))?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "delete_scheduled_task" if opts.includes_domain("tasks") => {
            let id = req_str("id")?;
            let reply = task_cli::delete(device, id, opts.thread)?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "run_scheduled_task" if opts.includes_domain("tasks") && !opts.tasks_only => {
            let id = req_str("id")?;
            let reply = task_cli::run_now(device, id, opts.thread)?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "list_peers" if opts.includes_domain("peers") => {
            return peer_ops::list_peers_tool(device).map(ToolOutput::text);
        }
        "ask_peer" if opts.includes_domain("peers") => {
            return peer_ops::ask_peer_tool(
                device,
                args,
                &PeerContext {
                    thread: opts.thread,
                    from_agent: opts.from_agent.clone(),
                    depth: opts.depth,
                    call_chain: opts.call_chain.clone(),
                },
            )
            .map(ToolOutput::text);
        }
        "create_bot" if opts.includes_domain("peers") => {
            return peer_ops::create_bot_tool(device, args).map(ToolOutput::text);
        }
        "update_bot" if opts.includes_domain("peers") => {
            return peer_ops::update_bot_tool(device, args).map(ToolOutput::text);
        }
        "delete_bot" if opts.includes_domain("peers") => {
            return peer_ops::delete_bot_tool(device, args).map(ToolOutput::text);
        }
        "list_groups" if opts.includes_domain("peers") => {
            return peer_ops::list_groups_tool(device).map(ToolOutput::text);
        }
        "create_group" if opts.includes_domain("peers") => {
            return peer_ops::create_group_tool(device, args).map(ToolOutput::text);
        }
        "add_bot_to_group" if opts.includes_domain("peers") => {
            return peer_ops::mutate_group_member_tool(device, args, opts.thread, true).map(ToolOutput::text);
        }
        "remove_bot_from_group" if opts.includes_domain("peers") => {
            return peer_ops::mutate_group_member_tool(device, args, opts.thread, false).map(ToolOutput::text);
        }
        "update_group" if opts.includes_domain("peers") => {
            return peer_ops::update_group_tool(device, args, opts.thread).map(ToolOutput::text);
        }
        "codeany_bot_admin" if opts.includes_domain("peers") => {
            let action = req_str("action")?;
            let out = match action {
                "show" => peer_ops::show_bot_tool(device, req_str("bot")?)?,
                "say" => peer_ops::say_bot_tool(device, req_str("bot")?, req_str("message")?)?,
                "memory_get" => peer_ops::bot_memory_get_tool(device, req_str("bot")?)?,
                "memory_set" => peer_ops::bot_memory_set_tool(
                    device,
                    req_str("bot")?,
                    args["content"].as_str().ok_or_else(|| anyhow!("content is required"))?,
                )?,
                "group_show" => peer_ops::show_group_tool(device, args["group"].as_str(), opts.thread)?,
                "group_say" => peer_ops::say_group_tool(device, args["group"].as_str(), opts.thread, req_str("message")?)?,
                "group_stop" => peer_ops::stop_group_tool(device, args["group"].as_str(), opts.thread)?,
                other => return Err(anyhow!("unknown bot admin action `{other}`")),
            };
            return Ok(ToolOutput::text(out));
        }
        "list_connectors" if connectors_available(opts) => {
            let reply = connector_cli::list(device)?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "connect_connector" if connectors_available(opts) => {
            let connector = req_str("connector")?;
            let reply = connector_cli::connect(device, connector, args["connection_id"].as_str())?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "wait_for_connector" if connectors_available(opts) => {
            let session_id = req_str("session_id")?;
            let reply = connector_cli::wait(device, session_id, args["connector"].as_str(), None)?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "search_connector_tools" if connectors_available(opts) => {
            let reply = connector_cli::search_tools(
                device,
                args["query"].as_str(),
                args["connector"].as_str(),
                args["limit"].as_u64(),
                args["offset"].as_u64(),
            )?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "describe_connector_tool" if connectors_available(opts) => {
            let tool = req_str("name")?;
            let reply = connector_cli::describe_tool(device, tool, args["connection_id"].as_str())?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "call_connector_read_tool" | "call_connector_write_tool" if connectors_available(opts) => {
            let tool = req_str("name")?;
            let arguments = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let write = name == "call_connector_write_tool";
            let reply = connector_cli::call_tool(device, tool, arguments, args["connection_id"].as_str(), write)?;
            return Ok(ToolOutput::text(format_connector_call_output(&reply)));
        }
        "codeany_fs" if opts.includes_domain("fs") => {
            let action = req_str("action")?;
            let mut params = args.as_object().cloned().unwrap_or_default();
            params.remove("action");
            params.remove("device");
            let reply = fs_cli::call_op(device, action, Value::Object(params))?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "codeany_term" if opts.includes_domain("term") => {
            let action = req_str("action")?;
            let reply = term_cli::mcp_op(device, action, args)?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "codeany_ssh" if opts.includes_domain("devices") => {
            let action = req_str("action")?;
            let reply = match action {
                "list" => ssh_cli::ssh_list()?,
                "add" | "test" => {
                    let host = req_str("host")?.to_string();
                    let name = args["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(&host).to_string();
                    let password = args["password"].as_str().map(str::to_string);
                    let identity_file = args["identity_file"].as_str().map(str::to_string);
                    let auth = if identity_file.is_some() {
                        codeany_core::ssh::Auth::Identity
                    } else if password.is_some() {
                        codeany_core::ssh::Auth::Password
                    } else {
                        codeany_core::ssh::Auth::Default
                    };
                    let server = codeany_core::ssh::Server {
                        id: args["id"].as_str().unwrap_or("").to_string(),
                        name,
                        host,
                        user: args["user"].as_str().filter(|s| !s.is_empty()).map(str::to_string),
                        port: args["port"].as_u64().map(|p| p as u16),
                        auth,
                        identity_file,
                        password,
                        core: false,
                    };
                    if action == "add" { ssh_cli::ssh_save(server)? } else { ssh_cli::ssh_test(server)? }
                }
                "remove" => ssh_cli::ssh_remove(req_str("id")?)?,
                "share" => ssh_cli::ssh_share(req_str("id")?)?,
                other => return Err(anyhow!("unknown ssh action `{other}`")),
            };
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "codeany_device_admin" if opts.includes_domain("devices") => {
            let action = req_str("action")?;
            let mut params = args.as_object().cloned().unwrap_or_default();
            params.remove("action");
            let reply = ssh_cli::device_admin(action, Value::Object(params))?;
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "codeany_workspace" if opts.includes_domain("threads") => {
            let action = req_str("action")?;
            let reply = match action {
                "list" => codeany_core::device_cli::call(device, "workspaces.list", json!({}))?,
                "create" => thread_cli::create_workspace(device, req_str("title")?)?,
                "rename" => thread_cli::rename_workspace(device, req_str("id")?, req_str("title")?)?,
                "delete" => thread_cli::delete_workspace(device, req_str("id")?)?,
                "add_project" => {
                    let path = req_str("path")?;
                    let mut p = json!({ "path": path });
                    if let Some(ws) = args["workspace"].as_str().filter(|s| !s.is_empty()) {
                        p["workspace"] = json!(ws);
                    }
                    codeany_core::device_cli::call(device, "workspaces.add_project", p)?
                }
                "remove_project" => thread_cli::remove_project(
                    device,
                    std::path::Path::new(req_str("path")?),
                    args["workspace"].as_str().filter(|s| !s.is_empty()),
                )?,
                "git_project" => codeany_core::device_cli::call(device, "git.project", json!({ "path": req_str("path")? }))?,
                other => return Err(anyhow!("unknown workspace action `{other}`")),
            };
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "codeany_thread_admin" if opts.includes_domain("threads") => {
            let action = req_str("action")?;
            let tid = args["thread_id"].as_u64().ok_or_else(|| anyhow!("thread_id is required"))?;
            let reply = match action {
                "approve" => thread_cli::approve_thread(device, tid, req_str("request_id")?, req_str("decision")?)?,
                "configure" => thread_cli::configure_thread(
                    device,
                    tid,
                    args["model"].as_str().map(str::to_string),
                    args["effort"].as_str().map(str::to_string),
                    args["access"].as_str().map(str::to_string),
                    args["title"].as_str().map(str::to_string),
                )?,
                "delete" => thread_cli::delete_thread(device, tid)?,
                other => return Err(anyhow!("unknown thread admin action `{other}`")),
            };
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "codeany_agents" if opts.includes_domain("agents") => {
            let action = req_str("action")?;
            let reply = match action {
                "list" => agents_cli::list_agents(device)?,
                "models" => agents_cli::list_models(device, req_str("agent")?)?,
                "test" => agents_cli::test_agent(device, req_str("agent")?)?,
                "usage" => agents_cli::usage_snapshot(device, args["force"].as_bool().unwrap_or(false))?,
                other => return Err(anyhow!("unknown agents action `{other}`")),
            };
            return Ok(ToolOutput::text(serde_json::to_string_pretty(&reply)?));
        }
        "codeany_browser" if opts.includes_domain("browser") => {
            let action = req_str("action")?;
            let session = args["session"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| opts.thread.map(|t| format!("thread:{t}")))
                .unwrap_or_else(|| "mcp".to_string());
            let mode = args["mode"].as_str();
            let reply = match action {
                "status" => browser_cli::status(device)?,
                "stop" => browser_cli::stop(device, Some(&session))?,
                "install_host" => {
                    let ids: Vec<String> = args["extension_ids"]
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                        .unwrap_or_default();
                    browser_cli::install_host(device, ids)?
                }
                "allow_site" => browser_cli::config(device, json!({ "allow_site": req_str("url")? }))?,
                "revoke_site" => browser_cli::config(device, json!({ "revoke_site": req_str("url")? }))?,
                other => {
                    let mut p = args.as_object().cloned().unwrap_or_default();
                    p.remove("action");
                    p.remove("device");
                    p.remove("mode");
                    p.remove("session");
                    browser_cli::call_action(device, other, Value::Object(p), mode, Some(&session), true)?
                }
            };
            return Ok(extract_tool_output_with_images(reply));
        }
        "codeany_computer" if opts.includes_domain("computer") => {
            let action = req_str("action")?;
            let session = args["session"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| opts.thread.map(|t| format!("thread:{t}")))
                .unwrap_or_else(|| "mcp".to_string());
            let reply = match action {
                "permissions" => computer_cli::permissions(device, args["request"].as_bool().unwrap_or(false))?,
                "stop" => computer_cli::stop(device, Some(&session))?,
                "reset" => computer_cli::reset(device, Some(&session))?,
                "enable" => computer_cli::config(device, json!({ "computer_use_enabled": true }))?,
                "disable" => computer_cli::config(device, json!({ "computer_use_enabled": false }))?,
                "allow_app" => computer_cli::config(device, json!({ "allow_app": req_str("app")? }))?,
                "revoke_app" => computer_cli::config(device, json!({ "revoke_app": req_str("app")? }))?,
                other => {
                    let mapped = if other == "ax_action" { "action" } else { other };
                    let mut p = args.as_object().cloned().unwrap_or_default();
                    p.remove("action");
                    p.remove("device");
                    p.remove("session");
                    if let Some(ax) = p.remove("ax_action") {
                        p.insert("action".into(), ax);
                    }
                    computer_cli::call_action(device, mapped, Value::Object(p), Some(&session), true)?
                }
            };
            return Ok(extract_tool_output_with_images(reply));
        }
        "codeany_skills" if opts.includes_domain("skills") => {
            let action = req_str("action")?;
            let text = match action {
                "list" => serde_json::to_string_pretty(&json!({
                    "skill": "codeany",
                    "topics": codeany_skills::topics(),
                    "files": codeany_skills::FILES.iter().map(|f| f.rel_path).collect::<Vec<_>>(),
                    "dir": codeany_core::paths::skills_dir(),
                }))?,
                "show" => codeany_skills::show(args["topic"].as_str())
                    .ok_or_else(|| anyhow!("unknown topic (available: {})", codeany_skills::topics().join(", ")))?
                    .to_string(),
                "status" => serde_json::to_string_pretty(&status_cli::collect(false)?)?,
                "doctor" => serde_json::to_string_pretty(&status_cli::collect(true)?)?,
                other => return Err(anyhow!("unknown skills action `{other}`")),
            };
            return Ok(ToolOutput::text(text));
        }
        _ if opts.tasks_only && opts.domains.is_none() => return Err(anyhow!("unknown tool {name}")),
        _ => {}
    }

    let id = || args["thread_id"].as_u64().ok_or_else(|| anyhow!("thread_id is required"));
    let wait = args["wait"].as_bool().unwrap_or(true);
    let follow = |id: u64, turn_id: &str| -> Result<ToolOutput> {
        if !wait {
            return Ok(ToolOutput::text(serde_json::to_string(&json!({"thread_id":id,"turn_id":turn_id}))?));
        }
        Ok(ToolOutput::text(match thread_cli::wait_for(device, id, turn_id, Some(WAIT))? {
            Some(ended) => match ended.error {
                None => format!("Thread {id} replied:\n\n{}", ended.reply),
                Some(error) => format!("Thread {id} ended with an error: {error}\n\n{}", ended.reply),
            },
            None => format!("Thread {id} is still working; read it later with get_thread."),
        }))
    };
    match name {
        "list_devices" if opts.includes_domain("devices") => codeany_core::device_cli::devices().map(ToolOutput::text),
        "list_threads" if opts.includes_domain("threads") => {
            Ok(ToolOutput::text(serde_json::to_string_pretty(&thread_cli::list(device, args["all"].as_bool().unwrap_or(false))?)?))
        }
        "list_workspaces" if opts.includes_domain("threads") => {
            Ok(ToolOutput::text(serde_json::to_string_pretty(&codeany_core::device_cli::call(device, "workspaces.list", json!({}))?)?))
        }
        "start_thread" if opts.includes_domain("threads") => {
            let prompt = args["prompt"].as_str().filter(|p| !p.trim().is_empty()).ok_or_else(|| anyhow!("prompt is required"))?;
            let text = |key: &str| args[key].as_str().filter(|v| !v.is_empty()).map(str::to_string);
            let start = Start {
                project: text("project").map(Into::into),
                workspace: text("workspace"),
                agent: text("agent"),
                agent_device: text("agent_device"),
                model: text("model"),
                effort: text("effort"),
                access: text("access"),
            };
            let (id, turn_id) = thread_cli::start_thread(device, prompt, start)?;
            follow(id, &turn_id)
        }
        "send_message" if opts.includes_domain("threads") => {
            let id = id()?;
            let message = args["message"].as_str().filter(|m| !m.trim().is_empty()).ok_or_else(|| anyhow!("message is required"))?;
            let turn_id = thread_cli::say(device, id, message)?;
            follow(id, &turn_id)
        }
        "get_thread" if opts.includes_domain("threads") => {
            let update = thread_cli::fetch(device, id()?)?;
            let title = update.meta.as_ref().map(|m| m.title.clone()).unwrap_or_default();
            Ok(ToolOutput::text(format!("# {title}\nstate: {}\n\n{}", thread_cli::state(&update.live), thread_cli::transcript(&update.items))))
        }
        "wait_for_turn" if opts.includes_domain("threads") => {
            let id = id()?;
            let turn_id = args["turn_id"].as_str().ok_or_else(|| anyhow!("turn_id is required"))?;
            Ok(ToolOutput::text(match thread_cli::wait_for(device, id, turn_id, Some(WAIT))? {
                Some(ended) => serde_json::to_string(&json!({"thread_id":id,"turn_id":turn_id,"reply":ended.reply,"error":ended.error}))?,
                None => format!("Thread {id} is still working."),
            }))
        }
        "stop_thread" if opts.includes_domain("threads") => {
            codeany_core::device_cli::call(device, "threads.stop", json!({ "id": id()? }))?;
            Ok(ToolOutput::text("Stopped."))
        }
        other => Err(anyhow!("unknown tool {other}")),
    }
}

fn extract_tool_output_with_images(mut value: Value) -> ToolOutput {
    let mut images = Vec::new();
    if let Some(obj) = value.as_object_mut()
        && let Some(arr) = obj.remove("images").and_then(|v| v.as_array().cloned())
    {
        for img in arr {
            let mime = img["mime_type"]
                .as_str()
                .or_else(|| img["mimeType"].as_str())
                .unwrap_or("image/png")
                .to_string();
            if let Some(data) = img["data"].as_str().filter(|s| !s.is_empty()) {
                images.push((mime, data.to_string()));
            }
        }
    }
    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
    ToolOutput { text, images }
}

fn format_connector_call_output(reply: &Value) -> String {
    if let Some(items) = reply["data"]["content"].as_array() {
        let texts: Vec<&str> = items
            .iter()
            .filter(|item| item["type"].as_str() == Some("text"))
            .filter_map(|item| item["text"].as_str())
            .collect();
        if !texts.is_empty() && texts.len() == items.len() {
            return texts.join("\n");
        }
    }
    serde_json::to_string_pretty(&reply["data"]).unwrap_or_else(|_| reply.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mcp_options() {
        let args: Vec<String> = ["--tasks-only", "--with-peers", "--thread", "42", "--from", "claude"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let parsed = parse_options(&args);
        assert!(parsed.tasks_only);
        assert!(parsed.with_peers);
        assert_eq!(parsed.thread, Some(42));
        assert_eq!(parsed.from_agent.as_deref(), Some("claude"));

        let eq: Vec<String> = ["--thread=99"].into_iter().map(str::to_string).collect();
        let parsed_eq = parse_options(&eq);
        assert!(!parsed_eq.tasks_only);
        assert!(!parsed_eq.with_peers);
        assert_eq!(parsed_eq.thread, Some(99));
    }

    #[test]
    fn tasks_only_exposes_only_scheduled_task_tools() {
        let opts = Options { tasks_only: true, thread: Some(12), ..Default::default() };
        let list = answer("tools/list", &json!({}), &opts).unwrap();
        let names: Vec<&str> = list["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(names, vec![
            "list_scheduled_tasks",
            "create_scheduled_task",
            "update_scheduled_task",
            "delete_scheduled_task",
        ]);
        // Non-task tools are rejected in tasks-only mode.
        let reply = answer("tools/call", &json!({ "name": "start_thread", "arguments": {} }), &opts).unwrap();
        assert_eq!(reply["isError"], true);
    }

    #[test]
    fn tasks_only_with_peers_exposes_peer_delegation_tools() {
        let opts = Options {
            tasks_only: true,
            with_peers: true,
            thread: Some(12),
            from_agent: Some("claude".into()),
            ..Default::default()
        };
        let list = answer("tools/list", &json!({}), &opts).unwrap();
        let names: Vec<&str> = list["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"list_peers"));
        assert!(names.contains(&"ask_peer"));
        assert!(names.contains(&"create_bot"));
        assert!(names.contains(&"update_bot"));
        assert!(names.contains(&"delete_bot"));
        assert!(names.contains(&"list_groups"));
        assert!(names.contains(&"create_group"));
        assert!(names.contains(&"add_bot_to_group"));
        assert!(names.contains(&"remove_bot_from_group"));
        assert!(names.contains(&"update_group"));
        assert!(names.contains(&"list_scheduled_tasks"));
        // Self-delegation is rejected by AGC DirectGuard.
        let self_call = answer(
            "tools/call",
            &json!({ "name": "ask_peer", "arguments": { "target": "claude", "query": "loop" } }),
            &opts,
        )
        .unwrap();
        assert_eq!(self_call["isError"], true);
    }

    #[test]
    fn full_mcp_includes_both_thread_and_task_tools() {
        let opts = Options { tasks_only: false, thread: None, ..Default::default() };
        let list = answer("tools/list", &json!({}), &opts).unwrap();
        let names: Vec<&str> = list["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"start_thread"));
        assert!(names.contains(&"create_scheduled_task"));
        assert!(names.contains(&"list_scheduled_tasks"));
        assert!(names.contains(&"update_scheduled_task"));
        assert!(names.contains(&"delete_scheduled_task"));
        assert!(names.contains(&"list_peers"));
        assert!(names.contains(&"ask_peer"));
    }

    #[test]
    fn builds_auto_inject_args_for_claude_and_codex() {
        let claude = build_session_extra_args(
            agl::agents::Protocol::Claude,
            "/Applications/CodeAny.app/Contents/MacOS/codeany",
            Some("/tmp/home"),
            42,
            "edit",
            Some("claude"),
            false,
        );
        assert_eq!(claude[0], "--mcp-config");
        let cfg: Value = serde_json::from_str(&claude[1]).unwrap();
        assert_eq!(cfg["mcpServers"]["codeany_tasks"]["command"], "/Applications/CodeAny.app/Contents/MacOS/codeany");
        assert_eq!(
            cfg["mcpServers"]["codeany_tasks"]["args"],
            json!(["mcp", "--tasks-only", "--with-peers", "--thread", "42", "--from", "claude"])
        );
        assert_eq!(cfg["mcpServers"]["codeany_tasks"]["env"]["CODEANY_HOME"], "/tmp/home");
        assert_eq!(&claude[2..], &["--allowedTools", "mcp__codeany_tasks__*"]);

        let claude_conn = build_session_extra_args(
            agl::agents::Protocol::Claude,
            "/Applications/CodeAny.app/Contents/MacOS/codeany",
            Some("/tmp/home"),
            42,
            "read_only",
            Some("claude"),
            true,
        );
        let cfg_conn: Value = serde_json::from_str(&claude_conn[1]).unwrap();
        assert_eq!(
            cfg_conn["mcpServers"]["codeany_tasks"]["args"],
            json!(["mcp", "--tasks-only", "--with-peers", "--thread", "42", "--with-connectors", "--from", "claude"])
        );
        assert!(claude_conn[3].contains("mcp__codeany_tasks__call_connector_read_tool"));
        assert!(!claude_conn[3].contains("call_connector_write_tool"));

        let codex = build_session_extra_args(
            agl::agents::Protocol::Codex,
            "/Applications/CodeAny.app/Contents/MacOS/codeany",
            Some("/tmp/home"),
            42,
            "full",
            Some("codex"),
            false,
        );
        assert_eq!(codex[0], "-c");
        assert_eq!(codex[1], r#"mcp_servers.codeany_tasks.command="/Applications/CodeAny.app/Contents/MacOS/codeany""#);
        assert_eq!(codex[2], "-c");
        assert_eq!(
            codex[3],
            r#"mcp_servers.codeany_tasks.args=["mcp","--tasks-only","--with-peers","--thread","42","--from","codex"]"#
        );
        assert_eq!(codex[4], "-c");
        assert_eq!(codex[5], r#"mcp_servers.codeany_tasks.env.CODEANY_HOME="/tmp/home""#);

        assert!(!supports_auto_inject(agl::agents::Protocol::Acp));

        let with_conn = Options { tasks_only: true, with_peers: true, with_connectors: true, ..Default::default() };
        let list = answer("tools/list", &json!({}), &with_conn).unwrap();
        let names: Vec<&str> = list["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"list_connectors"));
        assert!(names.contains(&"connect_connector"));
        assert!(names.contains(&"wait_for_connector"));
        assert!(names.contains(&"call_connector_read_tool"));
        assert!(names.contains(&"call_connector_write_tool"));
    }

    #[test]
    fn domains_filter_and_skills_tool_work() {
        let args: Vec<String> = ["--domains", "fs,skills"].into_iter().map(str::to_string).collect();
        let opts = parse_options(&args);
        assert_eq!(opts.domains.as_deref(), Some(&["fs".to_string(), "skills".to_string()][..]));
        let list = answer("tools/list", &json!({}), &opts).unwrap();
        let names: Vec<&str> = list["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(names, vec!["codeany_fs", "codeany_skills"]);

        // Calling a filtered-out tool fails cleanly.
        let blocked = answer("tools/call", &json!({ "name": "list_devices", "arguments": {} }), &opts).unwrap();
        assert_eq!(blocked["isError"], true);

        // `codeany_skills` returns embedded skill docs without needing a daemon.
        let listed = answer("tools/call", &json!({ "name": "codeany_skills", "arguments": { "action": "list" } }), &opts).unwrap();
        assert!(listed.get("isError").is_none());
        let text = listed["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("devices-ssh"));
        assert!(text.contains("browser-computer"));

        let shown = answer(
            "tools/call",
            &json!({ "name": "codeany_skills", "arguments": { "action": "show", "topic": "terminal-fs" } }),
            &opts,
        )
        .unwrap();
        assert!(shown["content"][0]["text"].as_str().unwrap().contains("codeany fs"));
    }

    #[test]
    fn full_mcp_exposes_complete_platform_surface() {
        let opts = Options::default();
        let list = answer("tools/list", &json!({}), &opts).unwrap();
        let names: Vec<&str> = list["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        for expected in [
            "list_devices",
            "codeany_ssh",
            "codeany_device_admin",
            "list_threads",
            "start_thread",
            "codeany_workspace",
            "codeany_thread_admin",
            "run_scheduled_task",
            "codeany_bot_admin",
            "codeany_fs",
            "codeany_term",
            "codeany_agents",
            "codeany_browser",
            "codeany_computer",
            "codeany_skills",
        ] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }
    }

    #[test]
    fn tool_output_renders_text_and_inline_images() {
        let out = ToolOutput {
            text: "Captured screenshot".into(),
            images: vec![("image/png".into(), "iVBORw0KGgo=".into())],
        };
        let blocks = out.to_mcp_content();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[1]["type"], "image");
        assert_eq!(blocks[1]["mimeType"], "image/png");
        assert_eq!(blocks[1]["data"], "iVBORw0KGgo=");

        let extracted = extract_tool_output_with_images(json!({
            "tab_id": 1,
            "images": [{ "mime_type": "image/jpeg", "data": "/9j/4AAQ" }]
        }));
        assert_eq!(extracted.images.len(), 1);
        assert_eq!(extracted.images[0].0, "image/jpeg");
        assert!(!extracted.text.contains("/9j/4AAQ"));
    }

    #[test]
    fn tasks_only_flags_control_browser_and_computer_tools() {
        let args: Vec<String> = [
            "--tasks-only",
            "--with-peers",
            "--with-browser",
            "--with-computer",
            "--thread",
            "7",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let opts = parse_options(&args);
        assert!(opts.with_browser);
        assert!(opts.with_computer);
        let list = answer("tools/list", &json!({}), &opts).unwrap();
        let names: Vec<&str> = list["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"codeany_browser"));
        assert!(names.contains(&"codeany_computer"));
    }

    #[test]
    fn automation_only_domains_expose_minimal_surface_with_session_param() {
        let args: Vec<String> = ["--domains", "browser,computer"].into_iter().map(str::to_string).collect();
        let opts = parse_options(&args);
        let init = answer("initialize", &json!({}), &opts).unwrap();
        assert_eq!(init["serverInfo"]["name"], "codeany-automation");
        assert!(init["instructions"].as_str().unwrap().contains("steps"));

        let list = answer("tools/list", &json!({}), &opts).unwrap();
        let tools = list["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(names, vec!["codeany_browser", "codeany_computer"]);
        for tool in tools {
            assert!(
                tool["inputSchema"]["properties"].get("session").is_some(),
                "missing session param on {}",
                tool["name"]
            );
        }
    }

    #[test]
    fn remote_workspace_mode_exposes_scoped_tools_and_respects_read_only() {
        let full_args: Vec<String> = [
            "--remote-workspace",
            "--device",
            "dev_mbp",
            "--cwd",
            "/Users/me/code/app",
            "--grant",
            "tok_123",
            "--access",
            "full",
            "--with-browser",
            "--with-computer",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let full_opts = parse_options(&full_args);
        let init = answer("initialize", &json!({}), &full_opts).unwrap();
        assert_eq!(init["serverInfo"]["name"], "codeany-workspace");
        let list = answer("tools/list", &json!({}), &full_opts).unwrap();
        let names: Vec<&str> = list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec!["Read", "Glob", "Grep", "Edit", "Write", "Bash", "Monitor", "TaskList", "TaskOutput", "TaskStop", "Browser", "Computer"]
        );

        let ro_args: Vec<String> = [
            "--remote-workspace",
            "--device",
            "dev_mbp",
            "--cwd",
            "/Users/me/code/app",
            "--grant",
            "tok_123",
            "--access",
            "read_only",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        let ro_opts = parse_options(&ro_args);
        let ro_list = answer("tools/list", &json!({}), &ro_opts).unwrap();
        let ro_names: Vec<&str> = ro_list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(ro_names, vec!["Read", "Glob", "Grep"]);
    }
}
