//! `codeany threads|run|say|show|stop|workspaces`: the threads of this
//! device, or of another (`--device`), from a terminal or an agent.
//!
//! Each command is a request to a device's `codeany` service, the one the
//! other devices use (see [`crate::sync`] and [`crate::live`]), sent
//! through the CodeAny running here (the app, or `codeany serve`): this
//! device's own threads and another's are reached the same way, and
//! nothing of another device is kept here.

use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use codeany_core::{
    device_cli::call,
    live::{Live, Update},
    threads::{ChatItem, Thread, UserMessage},
};

pub fn is_command(arg: &str) -> bool {
    matches!(
        arg,
        "threads"
            | "thread"
            | "run"
            | "say"
            | "show"
            | "watch"
            | "stop"
            | "approve"
            | "workspace"
            | "workspaces"
            | "project"
            | "projects"
    )
}

pub const USAGE: &str = "usage:
  codeany status | doctor [--json]                 service health, account, agents, permissions
  codeany threads [--all] [--json]                 list the threads
  codeany run [options] <prompt>                   start a thread
      --project <dir>     where it works (default: this folder)
      --workspace <id>    target workspace id
      --agent <name>      claude, codex, antigravity, pi, … (default claude)
      --agent-device <d>  run the agent on another connected device (Split Execution)
      --model <model>     --effort <level>  --access full|edit|ask|read_only (default full)
      --wait              wait for the reply and print it
  codeany say <thread> [--wait] <message>          send a message to a thread
  codeany show <thread> [--json]                   print a thread
  codeany watch <thread> [--json]                  follow updates until current work finishes
  codeany stop <thread>                            stop its turn
  codeany approve <thread> <request_id> allow|allow_session|deny
  codeany thread configure <thread> [--model ...] [--effort ...] [--access ...] [--title ...]
  codeany thread delete <thread>
  codeany workspaces [--json]                      list workspaces and projects
  codeany workspace create|rename|delete|add ...   manage workspaces and projects
  codeany project list|add|remove|git ...          manage projects and git status
  codeany bots [list|show|create|update|delete|say|memory]
  codeany groups [list|show|create|add|remove|update|say|stop]
  codeany peers | ask <target> <message>           private agent/bot messaging
  codeany tasks [list|create|update|delete|run]    manage scheduled tasks
  codeany connectors [list|connect|wait|access|search|describe|call]
  codeany term [list|new|split|send|read|status|close]
  codeany fs [ls|stat|read|write|edit|search|mkdir|rm]
  codeany browser [status|tabs|open|snapshot|click|type|screenshot|eval|close|allow-site|install-host]
  codeany computer [permissions|apps|state|open|click|type|key|scroll|drag|steps|enable|disable|allow-app]
  codeany agents [list|models|test] | usage        inspect installed agents, models, and usage
  codeany ssh [list|add|test|remove|share]         manage SSH servers
  codeany device [state|list|rename|revoke|unpair|measure]
  codeany devices | send | fetch | pair | invite | requests | accept
  codeany skills [list|show|sync|link|unlink]      inspect or link built-in CodeAny skills
  codeany cli [status|install|uninstall]           register or inspect global `codeany` on PATH
  codeany mcp [--domains ...]                      export CodeAny capabilities as MCP tools
  codeany serve | service | login | link | update  server lifecycle & account
every command takes --device <name>: run it on that device instead of this one";

/// Run one of the commands; the exit code.
pub fn run(args: &[String]) -> i32 {
    match cli(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

struct Args {
    command: String,
    words: Vec<String>,
    device: Option<String>,
    project: Option<String>,
    workspace: Option<String>,
    agent: Option<String>,
    agent_device: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    access: Option<String>,
    title: Option<String>,
    wait: bool,
    json: bool,
    all: bool,
}

fn parse(args: &[String]) -> Result<Args> {
    let mut it = args.iter();
    let command = it.next().cloned().unwrap_or_default();
    let mut out = Args {
        command,
        words: Vec::new(),
        device: None,
        project: None,
        workspace: None,
        agent: None,
        agent_device: None,
        model: None,
        effort: None,
        access: None,
        title: None,
        wait: false,
        json: false,
        all: false,
    };
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or_else(|| anyhow!("{name} needs a value"));
        match arg.as_str() {
            "--device" | "-d" => out.device = Some(value("--device")?),
            "--project" | "-p" => out.project = Some(value("--project")?),
            "--workspace" => out.workspace = Some(value("--workspace")?),
            "--agent" => out.agent = Some(value("--agent")?),
            "--agent-device" => out.agent_device = Some(value("--agent-device")?),
            "--model" | "-m" => out.model = Some(value("--model")?),
            "--effort" => out.effort = Some(value("--effort")?),
            "--access" => out.access = Some(value("--access")?),
            "--title" => out.title = Some(value("--title")?),
            "--wait" | "-w" => out.wait = true,
            "--json" => out.json = true,
            "--all" | "-a" => out.all = true,
            "-h" | "--help" => bail!("{USAGE}"),
            "--" => {
                out.words.extend(it.by_ref().cloned());
                break;
            }
            other if other.starts_with("--") => bail!("unknown option {other}\n{USAGE}"),
            _ => out.words.push(arg.clone()),
        }
    }
    Ok(out)
}

fn cli(args: &[String]) -> Result<()> {
    let a = parse(args)?;
    let device = a.device.as_deref();
    match a.command.as_str() {
        "threads" => threads(&a, device),
        "thread" => {
            let Some((sub, rest)) = a.words.split_first() else {
                return threads(&a, device);
            };
            match sub.as_str() {
                "list" | "ls" => threads(&a, device),
                "show" => {
                    let id = thread_id(rest.first().ok_or_else(|| anyhow!("thread id is required"))?)?;
                    let update = fetch(device, id)?;
                    println!("{}", serde_json::to_string_pretty(&update)?);
                    Ok(())
                }
                "stop" => {
                    let id = thread_id(rest.first().ok_or_else(|| anyhow!("thread id is required"))?)?;
                    call(device, "threads.stop", json!({ "id": id }))?;
                    Ok(())
                }
                "delete" | "rm" => {
                    let id = thread_id(rest.first().ok_or_else(|| anyhow!("thread id is required"))?)?;
                    let reply = delete_thread(device, id)?;
                    if a.json {
                        println!("{}", serde_json::to_string_pretty(&reply)?);
                    } else {
                        println!("deleted thread {id}");
                    }
                    Ok(())
                }
                "approve" => {
                    let [id, req_id, decision] = rest else {
                        bail!("usage: codeany thread approve <thread> <request_id> allow|allow_session|deny");
                    };
                    let reply = approve_thread(device, thread_id(id)?, req_id, decision)?;
                    if a.json {
                        println!("{}", serde_json::to_string_pretty(&reply)?);
                    } else {
                        println!("approved {req_id} ({decision})");
                    }
                    Ok(())
                }
                "configure" | "config" => {
                    let id = thread_id(rest.first().ok_or_else(|| anyhow!("thread id is required"))?)?;
                    let reply = configure_thread(
                        device,
                        id,
                        a.model.clone(),
                        a.effort.clone(),
                        a.access.clone(),
                        a.title.clone(),
                    )?;
                    println!("{}", serde_json::to_string_pretty(&reply)?);
                    Ok(())
                }
                other => bail!("unknown thread subcommand `{other}`\n{USAGE}"),
            }
        }
        "approve" => {
            let [id, req_id, decision] = a.words.as_slice() else {
                bail!("usage: codeany approve <thread> <request_id> allow|allow_session|deny");
            };
            let reply = approve_thread(device, thread_id(id)?, req_id, decision)?;
            if a.json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                println!("resolved {req_id}: {decision}");
            }
            Ok(())
        }
        "watch" => {
            let [id] = a.words.as_slice() else { bail!("usage: codeany watch <thread> [--json]"); };
            watch(device, thread_id(id)?, a.json)
        }
        "workspace" => {
            let Some((verb, rest)) = a.words.split_first() else { bail!("{USAGE}"); };
            match verb.as_str() {
                "list" | "ls" => {
                    let list = call(device, "workspaces.list", json!({}))?;
                    println!("{}", serde_json::to_string_pretty(&list)?);
                    Ok(())
                }
                "add" => {
                    let [path, ws_rest @ ..] = rest else { bail!("{USAGE}"); };
                    if ws_rest.len() > 1 { bail!("{USAGE}"); }
                    let path = if device.is_some() { PathBuf::from(path) } else { absolute(path)? };
                    let ws = call(device, "workspaces.add_project", json!({ "path": path, "workspace": ws_rest.first() }))?;
                    if a.json { println!("{}", serde_json::to_string_pretty(&ws)?); }
                    else { println!("{}", ws["id"].as_str().unwrap_or_default()); }
                    Ok(())
                }
                "create" => {
                    let title = text(rest, "a workspace name")?;
                    let ws = create_workspace(device, &title)?;
                    println!("{}", serde_json::to_string_pretty(&ws)?);
                    Ok(())
                }
                "rename" => {
                    let (id, name_words) = rest.split_first().ok_or_else(|| anyhow!("workspace id is required"))?;
                    let title = text(name_words, "a new name")?;
                    let ws = rename_workspace(device, id, &title)?;
                    println!("{}", serde_json::to_string_pretty(&ws)?);
                    Ok(())
                }
                "delete" | "rm" => {
                    let id = rest.first().ok_or_else(|| anyhow!("workspace id is required"))?;
                    let reply = delete_workspace(device, id)?;
                    println!("{}", serde_json::to_string_pretty(&reply)?);
                    Ok(())
                }
                other => bail!("unknown workspace subcommand `{other}`\n{USAGE}"),
            }
        }
        "project" | "projects" => {
            let verb = a.words.first().map(String::as_str).unwrap_or("list");
            let rest = if a.words.len() > 1 { &a.words[1..] } else { &[] };
            match verb {
                "list" | "ls" => {
                    let list = call(device, "workspaces.list", json!({}))?;
                    if a.json {
                        println!("{}", serde_json::to_string_pretty(&list)?);
                    } else {
                        for ws in list.as_array().into_iter().flatten() {
                            let title = ws["title"].as_str().unwrap_or("");
                            for project in ws["projects"].as_array().into_iter().flatten() {
                                println!("{}  [{}]", project.as_str().unwrap_or(""), title);
                            }
                        }
                    }
                    Ok(())
                }
                "add" => {
                    let path = rest.first().ok_or_else(|| anyhow!("project path is required"))?;
                    let path = if device.is_some() { PathBuf::from(path) } else { absolute(path)? };
                    let ws = call(device, "workspaces.add_project", json!({ "path": path, "workspace": a.workspace.as_deref().or(rest.get(1).map(String::as_str)) }))?;
                    println!("{}", serde_json::to_string_pretty(&ws)?);
                    Ok(())
                }
                "remove" | "rm" => {
                    let path = rest.first().ok_or_else(|| anyhow!("project path is required"))?;
                    let path = if device.is_some() { PathBuf::from(path) } else { absolute(path)? };
                    let reply = remove_project(device, &path, a.workspace.as_deref())?;
                    println!("{}", serde_json::to_string_pretty(&reply)?);
                    Ok(())
                }
                "git" => {
                    let path = match rest.first() {
                        Some(p) if device.is_some() => PathBuf::from(p),
                        Some(p) => absolute(p)?,
                        None if device.is_none() => std::env::current_dir()?,
                        None => bail!("project path is required when --device is set"),
                    };
                    let reply = call(device, "git.project", json!({ "path": path }))?;
                    println!("{}", serde_json::to_string_pretty(&reply)?);
                    Ok(())
                }
                other => bail!("unknown project subcommand `{other}`\n{USAGE}"),
            }
        }
        "workspaces" => {
            let list = call(device, "workspaces.list", json!({}))?;
            if a.json {
                println!("{}", serde_json::to_string_pretty(&list)?);
                return Ok(());
            }
            for ws in list.as_array().into_iter().flatten() {
                println!("{}  {}", ws["title"].as_str().unwrap_or(""), ws["id"].as_str().unwrap_or(""));
                for project in ws["projects"].as_array().into_iter().flatten() {
                    println!("    {}", project.as_str().unwrap_or(""));
                }
            }
            Ok(())
        }
        "run" => {
            let prompt = text(&a.words, "a prompt")?;
            // A folder here when the thread runs here; one on the device otherwise.
            let project = match (&a.project, device) {
                (Some(p), None) => Some(absolute(p)?),
                (Some(p), Some(_)) => Some(PathBuf::from(p)),
                (None, None) => Some(std::env::current_dir()?),
                (None, Some(_)) => None,
            };
            let start = Start {
                project,
                workspace: a.workspace.clone(),
                agent: a.agent.clone(),
                agent_device: a.agent_device.clone(),
                model: a.model.clone(),
                effort: a.effort.clone(),
                access: a.access.clone(),
            };
            let (id, turn_id) = start_thread(device, &prompt, start)?;
            if a.wait {
                eprintln!("thread {id}");
                wait(device, id, &turn_id)
            } else {
                println!("{id}");
                Ok(())
            }
        }
        "say" => {
            let (id, rest) = a.words.split_first().ok_or_else(|| anyhow!("which thread?\n{USAGE}"))?;
            let id = thread_id(id)?;
            let turn_id = say(device, id, &text(rest, "a message")?)?;
            if a.wait { wait(device, id, &turn_id) } else { Ok(()) }
        }
        "show" => {
            let id = thread_id(a.words.first().ok_or_else(|| anyhow!("which thread?\n{USAGE}"))?)?;
            let update = fetch(device, id)?;
            if a.json {
                println!("{}", serde_json::to_string_pretty(&update)?);
                return Ok(());
            }
            if let Some(meta) = &update.meta {
                println!("# {}", meta.title);
                if let Some(project) = &meta.project {
                    println!("{} · {}", project.display(), meta.agent);
                }
                println!();
            }
            print_items(&update.items);
            println!("{}", state(&update.live));
            Ok(())
        }
        "stop" => {
            let id = thread_id(a.words.first().ok_or_else(|| anyhow!("which thread?\n{USAGE}"))?)?;
            call(device, "threads.stop", json!({ "id": id }))?;
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}

/// How to start a thread; `None`s are the defaults.
#[derive(Default)]
pub struct Start {
    pub project: Option<PathBuf>,
    pub workspace: Option<String>,
    pub agent: Option<String>,
    pub agent_device: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub access: Option<String>,
}

fn resolve_agent_device(query: &str) -> Result<(String, String)> {
    let q = query.trim();
    if let Ok(list) = codeany_core::device_cli::desktop_call("devices.list", json!({}))
        && let Some(arr) = list.as_array()
    {
        let q_lower = q.to_lowercase();
        if let Some(d) = arr.iter().find(|d| {
            d["id"].as_str() == Some(q)
                || d["name"].as_str().is_some_and(|n| n.to_lowercase() == q_lower)
        }) {
            let id = d["id"].as_str().unwrap_or(q).to_string();
            let name = d["name"].as_str().unwrap_or(q).to_string();
            return Ok((id, name));
        }
    }
    Ok((q.to_string(), q.to_string()))
}

/// Start a thread on `device` with `prompt`; its id and the turn's.
pub fn start_thread(device: Option<&str>, prompt: &str, start: Start) -> Result<(u64, String)> {
    let agent = start.agent.unwrap_or_else(|| "claude".into());
    let access = start.access.unwrap_or_else(|| "full".into());
    anyhow::ensure!(matches!(access.as_str(),"full"|"edit"|"ask"|"read_only"), "unknown access level {access}");
    let mut thread = Thread::new(start.project, agent, access);
    thread.workspace = start.workspace;
    if let Some(runner) = start.agent_device.filter(|s| !s.trim().is_empty()) {
        let (id, name) = resolve_agent_device(&runner)?;
        thread.agent_machine = Some(id);
        thread.agent_machine_name = Some(name);
    }
    thread.model = start.model;
    thread.effort = start.effort;
    thread.title = prompt.lines().next().unwrap_or("").chars().take(60).collect();
    let turn_id = uuid::Uuid::new_v4().to_string();
    let message: UserMessage = prompt.into();
    call(device, "threads.prompt", json!({ "thread": thread, "turn_id": turn_id, "message": message }))?;
    Ok((thread.id, turn_id))
}

pub fn approve_thread(device: Option<&str>, id: u64, request_id: &str, decision: &str) -> Result<Value> {
    anyhow::ensure!(
        matches!(decision, "allow" | "allow_session" | "deny"),
        "decision must be allow, allow_session, or deny"
    );
    call(
        device,
        "threads.answer",
        json!({ "id": id, "request_id": request_id, "decision": decision }),
    )
}

pub fn configure_thread(
    device: Option<&str>,
    id: u64,
    model: Option<String>,
    effort: Option<String>,
    access: Option<String>,
    title: Option<String>,
) -> Result<Value> {
    if let Some(ref a) = access {
        anyhow::ensure!(matches!(a.as_str(), "full" | "edit" | "ask" | "read_only"), "unknown access level {a}");
    }
    let mut patch = serde_json::Map::new();
    patch.insert("id".into(), json!(id));
    if let Some(m) = model {
        patch.insert("model".into(), json!(if m.is_empty() { Value::Null } else { Value::String(m) }));
    }
    if let Some(e) = effort {
        patch.insert("effort".into(), json!(if e.is_empty() { Value::Null } else { Value::String(e) }));
    }
    if let Some(a) = access {
        patch.insert("access".into(), json!(a));
    }
    if let Some(t) = title {
        patch.insert("title".into(), json!(t));
    }
    call(device, "threads.patch", Value::Object(patch))
}

pub fn delete_thread(device: Option<&str>, id: u64) -> Result<Value> {
    call(device, "threads.delete", json!({ "id": id }))
}

pub fn create_workspace(device: Option<&str>, title: &str) -> Result<Value> {
    let ws = codeany_core::threads::Workspace::new(title.to_string(), None, None, None);
    let val = serde_json::to_value(&ws)?;
    call(device, "workspaces.put", json!({ "workspace": val }))?;
    Ok(val)
}

pub fn rename_workspace(device: Option<&str>, id: &str, title: &str) -> Result<Value> {
    let list: Vec<codeany_core::threads::Workspace> =
        serde_json::from_value(call(device, "workspaces.list", json!({}))?)?;
    let mut ws = list
        .into_iter()
        .find(|w| w.id == id || w.title.eq_ignore_ascii_case(id))
        .ok_or_else(|| anyhow!("workspace `{id}` not found"))?;
    ws.title = title.to_string();
    let val = serde_json::to_value(&ws)?;
    call(device, "workspaces.put", json!({ "workspace": val }))?;
    Ok(val)
}

pub fn delete_workspace(device: Option<&str>, id: &str) -> Result<Value> {
    call(device, "workspaces.delete", json!({ "id": id }))
}

pub fn remove_project(device: Option<&str>, path: &std::path::Path, workspace: Option<&str>) -> Result<Value> {
    let list: Vec<codeany_core::threads::Workspace> =
        serde_json::from_value(call(device, "workspaces.list", json!({}))?)?;
    let mut matched = None;
    for mut ws in list {
        if let Some(target_ws) = workspace
            && ws.id != target_ws
            && !ws.title.eq_ignore_ascii_case(target_ws)
        {
            continue;
        }
        let before = ws.projects.len();
        ws.projects.retain(|p| p != path);
        if ws.projects.len() != before {
            let val = serde_json::to_value(&ws)?;
            call(device, "workspaces.put", json!({ "workspace": val }))?;
            matched = Some(val);
            break;
        }
    }
    matched.ok_or_else(|| anyhow!("project {} not found in any workspace", path.display()))
}

/// Send `text` to thread `id` on `device`; the turn's id.
pub fn say(device: Option<&str>, id: u64, text: &str) -> Result<String> {
    let message: UserMessage = text.into();
    let turn_id = uuid::Uuid::new_v4().to_string();
    call(device, "threads.prompt", json!({ "id": id, "turn_id": turn_id, "message": message }))?;
    Ok(turn_id)
}

/// `device`'s threads, newest first, as JSON.
pub fn list(device: Option<&str>, all: bool) -> Result<Vec<Value>> {
    // From scratch, the service answers with every thread's meta and state.
    let reply = call(device, "threads.changes", json!({ "epoch": "", "cursor": 0 }))?;
    let mut updates: Vec<Update> = serde_json::from_value(reply.get("updates").cloned().unwrap_or_else(|| json!([])))?;
    updates.retain(|u| u.meta.as_ref().is_some_and(|m| all || !m.settled));
    updates.sort_by_key(|u| std::cmp::Reverse(u.meta.as_ref().map(|m| m.updated_at).unwrap_or(0)));
    Ok(updates
        .iter()
        .filter_map(|u| {
            let m = u.meta.as_ref()?;
            Some(json!({
                "id": m.id, "title": m.title, "project": m.project, "agent": m.agent,
                "workspace": m.workspace, "archived": m.settled, "updated_at": m.updated_at,
                "state": state(&u.live),
            }))
        })
        .collect())
}

fn threads(a: &Args, device: Option<&str>) -> Result<()> {
    let list = list(device, a.all)?;
    if a.json {
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    for t in &list {
        let project = t["project"].as_str().and_then(|p| p.rsplit('/').next()).unwrap_or_default();
        println!("{}  {:<10} {:<20} {}", t["id"], t["state"].as_str().unwrap_or(""), project, t["title"].as_str().unwrap_or(""));
    }
    Ok(())
}

pub fn state(live: &Live) -> &'static str {
    if live.running {
        "running"
    } else if !live.pending.is_empty() {
        "queued"
    } else if live.tasks.iter().any(|t| t.running()) {
        "background"
    } else {
        "idle"
    }
}

pub fn fetch(device: Option<&str>, id: u64) -> Result<Update> {
    let value = call(device, "threads.fetch", json!({ "id": id }))?;
    if value.is_null() {
        bail!("no thread {id} there");
    }
    Ok(serde_json::from_value(value)?)
}

/// Print visible changes while a turn or background task runs. JSON output
/// consists of complete snapshots, one per line.
fn watch(device: Option<&str>, id: u64, as_json: bool) -> Result<()> {
    use std::io::Write;
    let mut previous = String::new();
    loop {
        let update = fetch(device, id)?;
        if as_json {
            let value = serde_json::to_string(&update)?;
            if previous != value { println!("{value}"); }
            previous = value;
        } else {
            let text = transcript(&update.items).trim_end().to_string();
            if let Some(suffix) = text.strip_prefix(&previous) { print!("{suffix}"); }
            else if previous != text { print!("\n{text}"); }
            std::io::stdout().flush()?;
            previous = text;
        }
        if let Some(error) = update.live.pending.iter().find_map(|p|p.error.as_ref()) {
            bail!("{error}");
        }
        if state(&update.live) == "idle" {
            if !as_json { println!(); }
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

/// Follow thread `id` until turn `turn_id` ends; print the reply.
fn wait(device: Option<&str>, id: u64, turn_id: &str) -> Result<()> {
    let ended = wait_for(device, id, turn_id, None)?.ok_or_else(|| anyhow!("still running"))?;
    println!("{}", ended.reply);
    match ended.error {
        Some(error) => Err(anyhow!("{error}")),
        None => Ok(()),
    }
}

/// How a turn ended.
pub struct Ended {
    pub reply: String,
    pub error: Option<String>,
}

/// Follow thread `id` until turn `turn_id` ends, or `limit` passes (`None`).
pub fn wait_for(device: Option<&str>, id: u64, turn_id: &str, limit: Option<std::time::Duration>) -> Result<Option<Ended>> {
    let started = std::time::Instant::now();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(800));
        let update = fetch(device, id)?;
        if let Some(end) = update.live.ended.iter().find(|e| e.turn_id == turn_id) {
            return Ok(Some(Ended { reply: reply(&update.items[..end.items_end.unwrap_or(update.items.len()).min(update.items.len())]), error: end.error.clone() }));
        }
        if let Some(error) = update.live.pending.iter().find(|p| p.turn_id == turn_id).and_then(|p| p.error.clone()) {
            bail!("the message was not sent: {error}");
        }
        if limit.is_some_and(|limit| started.elapsed() > limit) {
            return Ok(None);
        }
    }
}

/// The agent's reply to the last message.
pub fn reply(items: &[ChatItem]) -> String {
    let start = items.iter().rposition(|i| matches!(i, ChatItem::User(_))).map_or(0, |i| i + 1);
    let mut out = Vec::new();
    for item in &items[start..] {
        match item {
            ChatItem::Assistant(text) => {
                out.push(codeany_core::ui_cards::degrade_ui_cards_to_markdown(text));
            }
            ChatItem::Error(text) => out.push(format!("error: {text}")),
            _ => {}
        }
    }
    out.join("\n\n")
}

fn print_items(items: &[ChatItem]) {
    print!("{}", transcript(items));
}

/// A thread's transcript as text.
pub fn transcript(items: &[ChatItem]) -> String {
    let mut out = String::new();
    for item in items {
        match item {
            ChatItem::User(message) => out.push_str(&format!("› {}\n\n", message.text)),
            ChatItem::Assistant(text) => {
                let text = codeany_core::ui_cards::degrade_ui_cards_to_markdown(text);
                out.push_str(&format!("{text}\n\n"));
            }
            ChatItem::Tool { title, .. } => out.push_str(&format!("  · {title}\n")),
            ChatItem::Error(text) => out.push_str(&format!("error: {text}\n\n")),
            ChatItem::Handoff { to_label, .. } => out.push_str(&format!("  → {to_label}\n")),
            _ => {}
        }
    }
    out
}

fn text(words: &[String], what: &str) -> Result<String> {
    let text = words.join(" ");
    if text.trim().is_empty() {
        bail!("give {what}\n{USAGE}");
    }
    Ok(text)
}

fn thread_id(word: &str) -> Result<u64> {
    word.parse().map_err(|_| anyhow!("{word} is not a thread id (see `codeany threads`)"))
}

fn absolute(path: &str) -> Result<PathBuf> {
    let path = match path.strip_prefix("~/") {
        Some(rest) => codeany_core::paths::user_home().join(rest),
        None => std::env::current_dir()?.join(path),
    };
    let path = path.canonicalize().map_err(|_| anyhow!("no folder {}", path.display()))?;
    if !path.is_dir() {
        bail!("{} is not a folder", path.display());
    }
    Ok(path)
}
