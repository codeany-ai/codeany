//! `codeany mcp`: CodeAny as an MCP server on stdin/stdout, for an agent
//! (Claude Code, Codex, ChatGPT…) to start and follow threads on this
//! device or another. Its tools are `codeany threads|run|say|show|stop`
//! ([`crate::thread_cli`]) and go the same way: through the CodeAny
//! running here, to a device's `codeany` service.

use std::io::{BufRead as _, Write as _};

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::thread_cli::{self, Start};

const PROTOCOL: &str = "2025-06-18";
/// How long a tool waits for a reply before handing back the thread's id.
const WAIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Serve until stdin closes; the exit code.
pub fn run() -> i32 {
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
        let reply = match answer(request["method"].as_str().unwrap_or(""), &request["params"]) {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(err) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("{err:#}") } }),
        };
        if writeln!(stdout, "{reply}").and_then(|()| stdout.flush()).is_err() {
            break;
        }
    }
    0
}

fn answer(method: &str, params: &Value) -> Result<Value> {
    match method {
        "initialize" => Ok(json!({
            "protocolVersion": match params["protocolVersion"].as_str() { Some(version @ ("2024-11-05" | "2025-03-26" | "2025-06-18")) => version, _ => PROTOCOL },
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "codeany", "version": env!("CARGO_PKG_VERSION") },
            "instructions": "CodeAny runs coding agents on the user's devices. Start a thread on a device \
                with start_thread (it waits for the agent's reply), continue it with send_message, and \
                read it with get_thread. Leave `device` out for this machine; list_devices names the others.",
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let args = &params["arguments"];
            // A tool that fails says so in its result, for the agent to read.
            Ok(match call_tool(name, args) {
                Ok(text) => json!({ "content": [{ "type": "text", "text": text }] }),
                Err(err) => json!({ "content": [{ "type": "text", "text": format!("{err:#}") }], "isError": true }),
            })
        }
        other => Err(anyhow!("unknown method {other}")),
    }
}

fn tools() -> Value {
    let device = json!({ "type": "string", "description": "The device to use, by name (see list_devices); leave out for this machine." });
    let thread = json!({ "type": "integer", "description": "The thread's id (see list_threads)." });
    let wait = json!({ "type": "boolean", "description": "Wait for the agent's reply (up to 10 minutes) and return it. Default true." });
    json!([
        {
            "name": "list_devices",
            "description": "The user's devices CodeAny can run agents on, and whether each can be reached now.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "list_threads",
            "description": "The threads on a device: id, title, project, agent, and state (running, queued, background, idle).",
            "inputSchema": { "type": "object", "properties": {
                "device": device,
                "all": { "type": "boolean", "description": "Include archived threads." },
            } },
        },
        {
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
        },
        {
            "name": "send_message",
            "description": "Send a message to a thread, queued behind its running turn if any.",
            "inputSchema": { "type": "object", "required": ["thread_id", "message"], "properties": {
                "thread_id": thread,
                "message": { "type": "string" },
                "device": device,
                "wait": wait,
            } },
        },
        {
            "name": "get_thread",
            "description": "A thread's transcript and state.",
            "inputSchema": { "type": "object", "required": ["thread_id"], "properties": { "thread_id": thread, "device": device } },
        },
        {
            "name": "wait_for_turn",
            "description": "Wait up to 10 minutes for a previously submitted turn, identified by the thread and turn IDs returned when wait was false.",
            "inputSchema": { "type":"object", "required":["thread_id","turn_id"], "properties":{
                "thread_id": thread,"turn_id":{"type":"string"},"device":device
            } },
        },
        {
            "name": "stop_thread",
            "description": "Stop a thread's running turn.",
            "inputSchema": { "type": "object", "required": ["thread_id"], "properties": { "thread_id": thread, "device": device } },
        },
        {
            "name": "list_workspaces",
            "description": "A device's workspaces and their project folders.",
            "inputSchema": { "type": "object", "properties": { "device": device } },
        },
    ])
}

fn call_tool(name: &str, args: &Value) -> Result<String> {
    let device = args["device"].as_str().filter(|d| !d.is_empty());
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
