//! `codeany mcp`: CodeAny as an MCP server on stdin/stdout, for an agent
//! (Claude Code, Codex, ChatGPT…) to manage scheduled tasks and threads on
//! this device or another.
//!
//! With `--tasks-only [--thread <id>]`, exposes only the scheduled-task tools
//! bound to that thread/bot/group context (used for automatic injection into
//! CodeAny's own local Claude and Codex sessions).

use std::io::{BufRead as _, Write as _};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::{
    task_cli,
    thread_cli::{self, Start},
};

const PROTOCOL: &str = "2025-06-18";
/// How long a tool waits for a reply before handing back the thread's id.
const WAIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Options {
    tasks_only: bool,
    thread: Option<u64>,
}

fn parse_options(args: &[String]) -> Options {
    let mut opts = Options {
        tasks_only: false,
        thread: std::env::var("CODEANY_THREAD").ok().and_then(|v| v.parse().ok()),
    };
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--tasks-only" {
            opts.tasks_only = true;
        } else if arg == "--thread" {
            if let Some(v) = it.next().and_then(|v| v.parse().ok()) {
                opts.thread = Some(v);
            }
        } else if let Some(v) = arg.strip_prefix("--thread=") {
            if let Ok(v) = v.parse() {
                opts.thread = Some(v);
            }
        }
    }
    opts
}

/// Whether `protocol` supports automatic `codeany_tasks` MCP injection via CLI `extra_args`.
pub fn supports_auto_inject(protocol: agl::agents::Protocol) -> bool {
    matches!(protocol, agl::agents::Protocol::Claude | agl::agents::Protocol::Codex)
}

/// Extra CLI arguments that attach the built-in `codeany_tasks` MCP server
/// (bound to `thread_id`) to a local Claude or Codex session.
pub fn session_extra_args(protocol: agl::agents::Protocol, thread_id: u64, access: &str) -> Option<Vec<String>> {
    if !supports_auto_inject(protocol) {
        return None;
    }
    let exe = std::env::current_exe().ok()?.to_string_lossy().into_owned();
    let home = std::env::var_os("CODEANY_HOME").map(|v| v.to_string_lossy().into_owned());
    Some(build_session_extra_args(protocol, &exe, home.as_deref(), thread_id, access))
}

fn build_session_extra_args(
    protocol: agl::agents::Protocol,
    exe: &str,
    codeany_home: Option<&str>,
    thread_id: u64,
    access: &str,
) -> Vec<String> {
    let mcp_args = ["mcp".to_string(), "--tasks-only".to_string(), "--thread".to_string(), thread_id.to_string()];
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
                    args.push("mcp__codeany_tasks__list_scheduled_tasks".to_string());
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

/// Serve until stdin closes; the exit code.
pub fn run(args: &[String]) -> i32 {
    let opts = parse_options(args);
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            let _ = writeln!(stdout, "{}", json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "parse error" } }));
            continue;
        };
        // Notifications are not answered.
        let Some(id) = request.get("id").cloned() else { continue };
        let reply = match answer(request["method"].as_str().unwrap_or(""), &request["params"], &opts) {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(err) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("{err:#}") } }),
        };
        if writeln!(stdout, "{reply}").and_then(|()| stdout.flush()).is_err() {
            break;
        }
    }
    0
}

fn answer(method: &str, params: &Value, opts: &Options) -> Result<Value> {
    match method {
        "initialize" => {
            let tz = crate::tasks::local_timezone();
            let (name, instructions) = if opts.tasks_only {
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
                        "CodeAny runs coding agents and scheduled tasks on the user's devices. Start a thread on a device \
                         with start_thread (it waits for the agent's reply), continue it with send_message, and \
                         read it with get_thread. Manage reminders and scheduled tasks with create_scheduled_task, \
                         list_scheduled_tasks, update_scheduled_task, and delete_scheduled_task (local timezone: {tz}). \
                         Leave `device` out for this machine; list_devices names the others."
                    ),
                )
            };
            Ok(json!({
                "protocolVersion": match params["protocolVersion"].as_str() { Some(version @ ("2024-11-05" | "2025-03-26" | "2025-06-18")) => version, _ => PROTOCOL },
                "capabilities": { "tools": {} },
                "serverInfo": { "name": name, "version": env!("CARGO_PKG_VERSION") },
                "instructions": instructions,
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools(opts) })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let args = &params["arguments"];
            // A tool that fails says so in its result, for the agent to read.
            Ok(match call_tool(name, args, opts) {
                Ok(text) => json!({ "content": [{ "type": "text", "text": text }] }),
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
        "fresh": { "type": "boolean", "description": "Start a fresh session/topic on each run instead of continuing prior context. Default false." }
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

    vec![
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
    ]
}

fn tools(opts: &Options) -> Value {
    if opts.tasks_only {
        return Value::Array(task_tools(false));
    }
    let device = json!({ "type": "string", "description": "The device to use, by name (see list_devices); leave out for this machine." });
    let thread = json!({ "type": "integer", "description": "The thread's id (see list_threads)." });
    let wait = json!({ "type": "boolean", "description": "Wait for the agent's reply (up to 10 minutes) and return it. Default true." });
    let mut all = vec![
        json!({
            "name": "list_devices",
            "description": "The user's devices CodeAny can run agents on, and whether each can be reached now.",
            "inputSchema": { "type": "object", "properties": {} },
        }),
        json!({
            "name": "list_threads",
            "description": "The threads on a device: id, title, project, agent, and state (running, queued, background, idle).",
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
                "agent": { "type": "string", "description": "claude, codex, … Default claude." },
                "model": { "type": "string" },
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
            "inputSchema": { "type": "object", "required": ["thread_id"], "properties": { "thread_id": thread, "device": device } },
        }),
        json!({
            "name": "wait_for_turn",
            "description": "Wait up to 10 minutes for a previously submitted turn, identified by the thread and turn IDs returned when wait was false.",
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
            "inputSchema": { "type": "object", "properties": { "device": device } },
        }),
    ];
    all.extend(task_tools(true));
    Value::Array(all)
}

fn call_tool(name: &str, args: &Value, opts: &Options) -> Result<String> {
    let device = if opts.tasks_only { None } else { args["device"].as_str().filter(|d| !d.is_empty()) };
    match name {
        "list_scheduled_tasks" => {
            let all = args["all"].as_bool().unwrap_or(false);
            let reply = task_cli::list(device, opts.thread, all)?;
            return Ok(serde_json::to_string_pretty(&reply)?);
        }
        "create_scheduled_task" => {
            let mut params = args.as_object().cloned().unwrap_or_default();
            params.remove("device");
            if let Some(tid) = opts.thread {
                params.entry("thread".to_string()).or_insert_with(|| json!(tid));
            }
            let reply = task_cli::create(device, Value::Object(params))?;
            return Ok(serde_json::to_string_pretty(&reply)?);
        }
        "update_scheduled_task" => {
            let mut params = args.as_object().cloned().unwrap_or_default();
            params.remove("device");
            if let Some(tid) = opts.thread {
                params.entry("thread".to_string()).or_insert_with(|| json!(tid));
            }
            let reply = task_cli::update(device, Value::Object(params))?;
            return Ok(serde_json::to_string_pretty(&reply)?);
        }
        "delete_scheduled_task" => {
            let id = args["id"]
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| anyhow!("id is required"))?;
            let reply = task_cli::delete(device, id, opts.thread)?;
            return Ok(serde_json::to_string_pretty(&reply)?);
        }
        _ if opts.tasks_only => return Err(anyhow!("unknown tool {name}")),
        _ => {}
    }

    let id = || args["thread_id"].as_u64().ok_or_else(|| anyhow!("thread_id is required"));
    let wait = args["wait"].as_bool().unwrap_or(true);
    let follow = |id: u64, turn_id: &str| -> Result<String> {
        if !wait {
            return Ok(serde_json::to_string(&json!({"thread_id":id,"turn_id":turn_id}))?);
        }
        Ok(match thread_cli::wait_for(device, id, turn_id, Some(WAIT))? {
            Some(ended) => match ended.error {
                None => format!("Thread {id} replied:\n\n{}", ended.reply),
                Some(error) => format!("Thread {id} ended with an error: {error}\n\n{}", ended.reply),
            },
            None => format!("Thread {id} is still working; read it later with get_thread."),
        })
    };
    match name {
        "list_devices" => crate::device_cli::devices(),
        "list_threads" => Ok(serde_json::to_string_pretty(&thread_cli::list(device, args["all"].as_bool().unwrap_or(false))?)?),
        "list_workspaces" => Ok(serde_json::to_string_pretty(&crate::device_cli::call(device, "workspaces.list", json!({}))?)?),
        "start_thread" => {
            let prompt = args["prompt"].as_str().filter(|p| !p.trim().is_empty()).ok_or_else(|| anyhow!("prompt is required"))?;
            let text = |key: &str| args[key].as_str().filter(|v| !v.is_empty()).map(str::to_string);
            let start = Start {
                project: text("project").map(Into::into),
                agent: text("agent"),
                model: text("model"),
                access: text("access"),
            };
            let (id, turn_id) = thread_cli::start_thread(device, prompt, start)?;
            follow(id, &turn_id)
        }
        "send_message" => {
            let id = id()?;
            let message = args["message"].as_str().filter(|m| !m.trim().is_empty()).ok_or_else(|| anyhow!("message is required"))?;
            let turn_id = thread_cli::say(device, id, message)?;
            follow(id, &turn_id)
        }
        "get_thread" => {
            let update = thread_cli::fetch(device, id()?)?;
            let title = update.meta.as_ref().map(|m| m.title.clone()).unwrap_or_default();
            Ok(format!("# {title}\nstate: {}\n\n{}", thread_cli::state(&update.live), thread_cli::transcript(&update.items)))
        }
        "wait_for_turn" => {
            let id = id()?;
            let turn_id = args["turn_id"].as_str().ok_or_else(|| anyhow!("turn_id is required"))?;
            Ok(match thread_cli::wait_for(device, id, turn_id, Some(WAIT))? {
                Some(ended) => serde_json::to_string(&json!({"thread_id":id,"turn_id":turn_id,"reply":ended.reply,"error":ended.error}))?,
                None => format!("Thread {id} is still working."),
            })
        }
        "stop_thread" => {
            crate::device_cli::call(device, "threads.stop", json!({ "id": id()? }))?;
            Ok("Stopped.".into())
        }
        other => Err(anyhow!("unknown tool {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mcp_options() {
        let args: Vec<String> = ["--tasks-only", "--thread", "42"].into_iter().map(str::to_string).collect();
        assert_eq!(parse_options(&args), Options { tasks_only: true, thread: Some(42) });

        let eq: Vec<String> = ["--thread=99"].into_iter().map(str::to_string).collect();
        assert_eq!(parse_options(&eq), Options { tasks_only: false, thread: Some(99) });
    }

    #[test]
    fn tasks_only_exposes_only_scheduled_task_tools() {
        let opts = Options { tasks_only: true, thread: Some(12) };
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
    fn full_mcp_includes_both_thread_and_task_tools() {
        let opts = Options { tasks_only: false, thread: None };
        let list = answer("tools/list", &json!({}), &opts).unwrap();
        let names: Vec<&str> = list["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"start_thread"));
        assert!(names.contains(&"create_scheduled_task"));
        assert!(names.contains(&"list_scheduled_tasks"));
        assert!(names.contains(&"update_scheduled_task"));
        assert!(names.contains(&"delete_scheduled_task"));
    }

    #[test]
    fn builds_auto_inject_args_for_claude_and_codex() {
        let claude = build_session_extra_args(
            agl::agents::Protocol::Claude,
            "/Applications/CodeAny.app/Contents/MacOS/codeany",
            Some("/tmp/home"),
            42,
            "edit",
        );
        assert_eq!(claude[0], "--mcp-config");
        let cfg: Value = serde_json::from_str(&claude[1]).unwrap();
        assert_eq!(cfg["mcpServers"]["codeany_tasks"]["command"], "/Applications/CodeAny.app/Contents/MacOS/codeany");
        assert_eq!(cfg["mcpServers"]["codeany_tasks"]["args"], json!(["mcp", "--tasks-only", "--thread", "42"]));
        assert_eq!(cfg["mcpServers"]["codeany_tasks"]["env"]["CODEANY_HOME"], "/tmp/home");
        assert_eq!(&claude[2..], &["--allowedTools", "mcp__codeany_tasks__*"]);

        let codex = build_session_extra_args(
            agl::agents::Protocol::Codex,
            "/Applications/CodeAny.app/Contents/MacOS/codeany",
            Some("/tmp/home"),
            42,
            "full",
        );
        assert_eq!(codex[0], "-c");
        assert_eq!(codex[1], r#"mcp_servers.codeany_tasks.command="/Applications/CodeAny.app/Contents/MacOS/codeany""#);
        assert_eq!(codex[2], "-c");
        assert_eq!(codex[3], r#"mcp_servers.codeany_tasks.args=["mcp","--tasks-only","--thread","42"]"#);
        assert_eq!(codex[4], "-c");
        assert_eq!(codex[5], r#"mcp_servers.codeany_tasks.env.CODEANY_HOME="/tmp/home""#);

        assert!(!supports_auto_inject(agl::agents::Protocol::Acp));
    }
}
