//! `codeany term`: Rex-style CLI for AI agents and scripts to inspect, split,
//! control, read output from, and report status on persistent terminal panes
//! (locally or on any connected remote device via `--device`).

use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use codeany_core::{
    pty_host::{MuxMeta, SERVICE as PTY_SERVICE},
    terminal_model::{SplitAxis, TerminalPage, TerminalWorkspaceStore},
};

pub fn is_command(arg: &str) -> bool {
    matches!(arg, "term" | "terminal")
}

pub const USAGE: &str = "usage:
  codeany term list [--device <name>] [--json]
  codeany term new [--page <name>] [--parent <page_id>] [--cwd <dir>] [--cmd <command>] [--device <name>] [--json]
  codeany term split [right|down] [--pane <id>] [--cwd <dir>] [--cmd <command>] [--device <name>] [--json]
  codeany term send <pane_id> <text...> [--no-enter] [--device <name>] [--json]
  codeany term read [pane_id] [--lines <n>] [--raw] [--device <name>] [--json]
  codeany term status [--pane <id>] [--kind working|waiting|done|error] [--title <title>] [--agent <name>] [--clear] [--device <name>] [<text...>]
  codeany term close [pane_id] [--device <name>] [--json]
  codeany term daemon [status|stop]";

pub fn run(args: &[String]) -> i32 {
    match cli(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

fn cli(args: &[String]) -> Result<()> {
    let sub = args.get(1).map(String::as_str).unwrap_or("list");
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{USAGE}");
        return Ok(());
    }
    let rest = if args.len() > 2 { &args[2..] } else { &[] };
    match sub {
        "list" | "ls" => cmd_list(rest),
        "new" => cmd_new(rest),
        "split" => cmd_split(rest),
        "send" => cmd_send(rest),
        "read" => cmd_read(rest),
        "status" => cmd_status(rest),
        "close" | "kill" => cmd_close(rest),
        "daemon" => cmd_daemon(rest),
        other => bail!("unknown term command `{other}`\n\n{USAGE}"),
    }
}

fn env_pane_id() -> Option<String> {
    std::env::var("CODEANY_PANE_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Unified MCP/CLI dispatcher for persistent terminal operations.
pub fn mcp_op(device: Option<&str>, action: &str, args: &Value) -> Result<Value> {
    match action {
        "list" | "ls" => pty_request(device, json!({ "list": {} })),
        "read" => {
            let pane = args["pane"].as_str().ok_or_else(|| anyhow!("pane is required"))?;
            let lines = args["lines"].as_u64().unwrap_or(100);
            let raw = args["raw"].as_bool().unwrap_or(false);
            pty_request(device, json!({ "read": { "id": pane, "lines": lines, "raw": raw } }))
        }
        "send" => {
            let pane = args["pane"].as_str().ok_or_else(|| anyhow!("pane is required"))?;
            let text = args["text"].as_str().ok_or_else(|| anyhow!("text is required"))?;
            let enter = !args["no_enter"].as_bool().unwrap_or(false);
            let mut data = text.to_string();
            if enter {
                data.push('\r');
            }
            pty_request(device, json!({ "send": { "id": pane, "data": data } }))
        }
        "close" | "kill" => {
            let pane = args["pane"].as_str().ok_or_else(|| anyhow!("pane is required"))?;
            pty_request(device, json!({ "kill": { "id": pane } }))
        }
        "new" => {
            let cwd = args["cwd"].as_str().map(str::to_string);
            let cmd = args["cmd"].as_str().map(str::to_string);
            let cols = args["cols"].as_u64().unwrap_or(120) as u16;
            let rows = args["rows"].as_u64().unwrap_or(32) as u16;
            pty_request(
                device,
                json!({
                    "create": {
                        "cwd": cwd,
                        "command": cmd,
                        "cols": cols,
                        "rows": rows,
                    }
                }),
            )
        }
        other => bail!("unknown term action `{other}`"),
    }
}

/// Send one JSON request to the persistent `codeany.pty` daemon (local or remote).
fn pty_request(device: Option<&str>, payload: Value) -> Result<Value> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let url = if device.is_none() && cfg!(unix) {
        let is_read_only_probe = payload.get("list").is_some() || payload.get("kill").is_some();
        if is_read_only_probe {
            match rt.block_on(codeany_core::pty_host::existing_daemon_url()) {
                Some(url) => url,
                None => {
                    return Ok(if payload.get("list").is_some() {
                        json!({ "ok": true, "sessions": [] })
                    } else {
                        json!({ "ok": true, "killed": false })
                    });
                }
            }
        } else {
            rt.block_on(codeany_core::pty_host::server_url())?
        }
    } else {
        let params = json!({ "machine": device, "service": PTY_SERVICE });
        let reply = codeany_core::device_cli::desktop_call("backend.open", params)
            .context("CodeAny background service is not running")?;
        reply
            .as_str()
            .context("CodeAny did not return a terminal service URL")?
            .to_string()
    };

    rt.block_on(async move {
        let (mut ws, _) = tokio_tungstenite::connect_async(&url)
            .await
            .context("connect to terminal multiplexer")?;
        ws.send(Message::Text(payload.to_string().into())).await?;
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next())
            .await
            .context("terminal multiplexer timed out")?;
        let text = match first {
            Some(Ok(Message::Text(text))) => text,
            other => bail!("unexpected terminal multiplexer reply: {other:?}"),
        };
        let _ = ws.close(None).await;
        let value: Value = serde_json::from_str(&text).context("parse terminal multiplexer reply")?;
        if let Some(err) = value["error"].as_str() {
            bail!("{err}");
        }
        Ok(value)
    })
}

fn cmd_daemon(args: &[String]) -> Result<()> {
    let action = args.first().map(String::as_str).unwrap_or("status");
    match action {
        "status" => {
            if let Some(info) = codeany_core::pty_host::read_daemon_info() {
                println!(
                    "pty-daemon running (pid {}, port {}, protocol {}, v{})",
                    info.pid, info.port, info.protocol, info.version
                );
            } else {
                println!("pty-daemon is not running.");
            }
            Ok(())
        }
        "stop" => {
            if codeany_core::pty_host::stop_daemon()? {
                println!("Stopped pty-daemon.");
            } else {
                println!("pty-daemon is not running.");
            }
            Ok(())
        }
        other => bail!("unknown daemon action `{other}`\n\n{USAGE}"),
    }
}

fn cmd_list(args: &[String]) -> Result<()> {
    let mut device: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--device" => {
                i += 1;
                device = args.get(i).cloned();
            }
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => bail!("unexpected argument `{other}`"),
        }
        i += 1;
    }

    let reply = pty_request(device.as_deref(), json!({ "list": {} }))?;
    let sessions: Vec<MuxMeta> = serde_json::from_value(reply["sessions"].clone()).unwrap_or_default();
    if as_json {
        println!("{}", serde_json::to_string_pretty(&json!({ "sessions": sessions }))?);
        return Ok(());
    }
    if sessions.is_empty() {
        println!("No active terminal sessions.");
        return Ok(());
    }
    for s in sessions {
        let state = if s.exited {
            "exited".to_string()
        } else if let Some(kind) = &s.status_kind {
            if let Some(text) = &s.status {
                format!("{kind}: {text}")
            } else {
                kind.clone()
            }
        } else if let Some(text) = &s.status {
            text.clone()
        } else {
            "running".to_string()
        };
        let agent = s.agent.as_deref().unwrap_or("-");
        let title = s.title.as_deref().unwrap_or("Terminal");
        let cwd = s.cwd.as_deref().unwrap_or("");
        println!("{}\t[{}]\t{}\t{}\t{}", s.id, state, agent, title, cwd);
    }
    Ok(())
}

fn cmd_new(args: &[String]) -> Result<()> {
    let mut page_name: Option<String> = None;
    let mut parent: Option<String> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut cmd: Option<String> = None;
    let mut device: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--page" => {
                i += 1;
                page_name = args.get(i).cloned();
            }
            "--parent" => {
                i += 1;
                parent = args.get(i).cloned();
            }
            "--cwd" => {
                i += 1;
                cwd = args.get(i).map(PathBuf::from);
            }
            "--cmd" | "--command" => {
                i += 1;
                cmd = args.get(i).cloned();
            }
            "--device" => {
                i += 1;
                device = args.get(i).cloned();
            }
            "--json" => as_json = true,
            other => bail!("unexpected argument `{other}`"),
        }
        i += 1;
    }

    let mut store = TerminalWorkspaceStore::load();
    let ws = store.workspace_mut(None);
    let page_id = ws.create_page(parent.as_deref(), page_name, cwd.clone());
    let (tab_id, pane_id) = {
        let page = ws.find_page(&page_id).ok_or_else(|| anyhow!("failed to create page"))?;
        let tab = page.active_tab().ok_or_else(|| anyhow!("page has no tab"))?;
        (tab.id.clone(), tab.focused_pane.clone())
    };
    if device.is_none() {
        store.save();
    }

    // Spawn the persistent background session right away (and run `--cmd` if given).
    let _ = pty_request(
        device.as_deref(),
        json!({
            "attach": {
                "id": pane_id,
                "cwd": cwd.as_ref().map(|p| p.display().to_string()),
                "cols": 100,
                "rows": 30,
                "command": cmd,
            }
        }),
    )?;

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "page_id": page_id,
                "tab_id": tab_id,
                "pane_id": pane_id,
            }))?
        );
    } else {
        println!("{pane_id}");
    }
    Ok(())
}

fn cmd_split(args: &[String]) -> Result<()> {
    let mut axis = SplitAxis::Horizontal;
    let mut pane: Option<String> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut cmd: Option<String> = None;
    let mut device: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "right" | "horizontal" | "h" => axis = SplitAxis::Horizontal,
            "down" | "vertical" | "v" => axis = SplitAxis::Vertical,
            "--pane" => {
                i += 1;
                pane = args.get(i).cloned();
            }
            "--cwd" => {
                i += 1;
                cwd = args.get(i).map(PathBuf::from);
            }
            "--cmd" | "--command" => {
                i += 1;
                cmd = args.get(i).cloned();
            }
            "--device" => {
                i += 1;
                device = args.get(i).cloned();
            }
            "--json" => as_json = true,
            other => bail!("unexpected argument `{other}`"),
        }
        i += 1;
    }

    let target_pane = pane.or_else(env_pane_id);
    let mut store = TerminalWorkspaceStore::load();
    let ws = store.workspace_mut(None);
    ws.ensure_initial_page(cwd.clone());

    let new_pane_id = if let Some(ref target) = target_pane {
        split_pane_in_pages(&mut ws.pages, target, axis, cwd.clone())
    } else {
        ws.active_page_mut()
            .and_then(|page| {
                let fallback = cwd.clone().or_else(|| page.cwd.clone());
                page.active_tab_mut()?.split_focused(axis, fallback)
            })
    }
    .ok_or_else(|| anyhow!("could not find target pane to split"))?;

    if device.is_none() {
        store.save();
    }

    let _ = pty_request(
        device.as_deref(),
        json!({
            "attach": {
                "id": new_pane_id,
                "cwd": cwd.as_ref().map(|p| p.display().to_string()),
                "cols": 100,
                "rows": 30,
                "command": cmd,
            }
        }),
    )?;

    if as_json {
        println!("{}", serde_json::to_string_pretty(&json!({ "pane_id": new_pane_id }))?);
    } else {
        println!("{new_pane_id}");
    }
    Ok(())
}

fn split_pane_in_pages(
    pages: &mut [TerminalPage],
    target_pane: &str,
    axis: SplitAxis,
    cwd: Option<PathBuf>,
) -> Option<String> {
    for page in pages {
        let page_cwd = page.cwd.clone();
        for tab in &mut page.tabs {
            if tab.root.contains_pane(target_pane) {
                return tab.split_pane(target_pane, axis, cwd.or(page_cwd));
            }
        }
    }
    None
}

fn cmd_send(args: &[String]) -> Result<()> {
    let mut device: Option<String> = None;
    let mut enter = true;
    let mut as_json = false;
    let mut positional: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--device" => {
                i += 1;
                device = args.get(i).cloned();
            }
            "--no-enter" => enter = false,
            "--json" => as_json = true,
            other => positional.push(other.to_string()),
        }
        i += 1;
    }
    if positional.len() < 2 {
        bail!("usage: codeany term send <pane_id> <text...> [--no-enter]");
    }
    let pane_id = &positional[0];
    let text = positional[1..].join(" ");
    let reply = pty_request(
        device.as_deref(),
        json!({ "send": { "id": pane_id, "text": text, "enter": enter } }),
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    }
    Ok(())
}

fn cmd_read(args: &[String]) -> Result<()> {
    let mut pane_id: Option<String> = None;
    let mut lines: usize = 80;
    let mut raw = false;
    let mut device: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--lines" | "-n" => {
                i += 1;
                lines = args
                    .get(i)
                    .and_then(|s| s.parse().ok())
                    .context("--lines expects a positive number")?;
            }
            "--raw" => raw = true,
            "--device" => {
                i += 1;
                device = args.get(i).cloned();
            }
            "--json" => as_json = true,
            other if !other.starts_with('-') && pane_id.is_none() => {
                pane_id = Some(other.to_string());
            }
            other => bail!("unexpected argument `{other}`"),
        }
        i += 1;
    }
    let id = pane_id
        .or_else(env_pane_id)
        .context("provide a <pane_id> or run inside a CodeAny terminal pane")?;
    let reply = pty_request(
        device.as_deref(),
        json!({ "read": { "id": id, "lines": lines, "raw": raw } }),
    )?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else if let Some(text) = reply["text"].as_str() {
        println!("{text}");
    }
    Ok(())
}

fn cmd_status(args: &[String]) -> Result<()> {
    let mut pane_id: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut title: Option<String> = None;
    let mut agent: Option<String> = None;
    let mut clear = false;
    let mut device: Option<String> = None;
    let mut as_json = false;
    let mut text_parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pane" => {
                i += 1;
                pane_id = args.get(i).cloned();
            }
            "--kind" => {
                i += 1;
                kind = args.get(i).cloned();
            }
            "--title" => {
                i += 1;
                title = args.get(i).cloned();
            }
            "--agent" => {
                i += 1;
                agent = args.get(i).cloned();
            }
            "--clear" => clear = true,
            "--device" => {
                i += 1;
                device = args.get(i).cloned();
            }
            "--json" => as_json = true,
            other => text_parts.push(other.to_string()),
        }
        i += 1;
    }
    let id = pane_id
        .or_else(env_pane_id)
        .context("provide --pane <id> or run inside a CodeAny terminal pane")?;
    let mut payload = json!({ "id": id });
    if clear {
        payload["status"] = json!("");
        payload["kind"] = json!("");
    } else {
        if !text_parts.is_empty() {
            payload["status"] = json!(text_parts.join(" "));
        }
        if let Some(kind) = kind {
            payload["kind"] = json!(kind);
        }
    }
    if let Some(title) = title {
        payload["title"] = json!(title);
    }
    if let Some(agent) = agent {
        payload["agent"] = json!(agent);
    }
    let reply = pty_request(device.as_deref(), json!({ "set_status": payload }))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    }
    Ok(())
}

fn cmd_close(args: &[String]) -> Result<()> {
    let mut pane_id: Option<String> = None;
    let mut device: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--device" => {
                i += 1;
                device = args.get(i).cloned();
            }
            "--json" => as_json = true,
            other if !other.starts_with('-') && pane_id.is_none() => {
                pane_id = Some(other.to_string());
            }
            other => bail!("unexpected argument `{other}`"),
        }
        i += 1;
    }
    let id = pane_id
        .or_else(env_pane_id)
        .context("provide a <pane_id> or run inside a CodeAny terminal pane")?;
    let reply = pty_request(device.as_deref(), json!({ "kill": { "id": id } }))?;

    if device.is_none() {
        let mut store = TerminalWorkspaceStore::load();
        let ws = store.workspace_mut(None);
        if close_pane_in_pages(&mut ws.pages, &id) {
            store.save();
        }
    }

    if as_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    }
    Ok(())
}

fn close_pane_in_pages(pages: &mut [TerminalPage], pane_id: &str) -> bool {
    for page in pages {
        for ix in 0..page.tabs.len() {
            if page.tabs[ix].root.contains_pane(pane_id) {
                if !page.tabs[ix].close_pane(pane_id) {
                    page.tabs.remove(ix);
                    page.ensure_tab();
                }
                return true;
            }
        }
    }
    false
}
