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

use crate::{
    device_cli::call,
    live::{Live, Update},
    threads::{ChatItem, Thread, UserMessage},
};

pub fn is_command(arg: &str) -> bool {
    matches!(arg, "threads" | "run" | "say" | "show" | "watch" | "stop" | "workspace" | "workspaces")
}

pub const USAGE: &str = "usage:
  codeany threads [--all] [--json]                 list the threads
  codeany run [options] <prompt>                   start a thread
      --project <dir>   where it works (default: this folder; on another
                        device, its own folder for the thread)
      --agent <name>    claude, codex, … (default claude)
      --model <model>   --access full|edit|ask|read_only (default full)
      --wait            wait for the reply and print it
  codeany say <thread> [--wait] <message>          send a message to a thread
  codeany show <thread> [--json]                   print a thread
  codeany watch <thread> [--json]                  follow updates until the current work finishes
  codeany stop <thread>                            stop its turn
  codeany workspaces [--json]                      list the workspaces
  codeany workspace add <path> [workspace-id]      add a project to a workspace on its owner
  codeany tasks [list|create|update|delete|run]    manage scheduled tasks
every command takes --device <name>: run it on that device instead of this one
  codeany serve                                    run CodeAny here without a window
  codeany service install|uninstall|status|stop    manage the background service
  codeany login [--force]                          sign in with your codeany.ai account
  codeany update                                   update a standalone server install
  codeany pair <authorization code>                connect this machine to a device
  codeany link <relay url> <pairing code>          link this machine to your account
  codeany devices | send | fetch                   the other devices, and files to and from them
  codeany mcp                                      these commands as MCP tools, on stdio";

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
    agent: Option<String>,
    model: Option<String>,
    access: Option<String>,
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
        agent: None,
        model: None,
        access: None,
        wait: false,
        json: false,
        all: false,
    };
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().cloned().ok_or_else(|| anyhow!("{name} needs a value"));
        match arg.as_str() {
            "--device" | "-d" => out.device = Some(value("--device")?),
            "--project" | "-p" => out.project = Some(value("--project")?),
            "--agent" => out.agent = Some(value("--agent")?),
            "--model" | "-m" => out.model = Some(value("--model")?),
            "--access" => out.access = Some(value("--access")?),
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
        "watch" => {
            let [id] = a.words.as_slice() else { bail!("usage: codeany watch <thread> [--json]"); };
            watch(device, thread_id(id)?, a.json)
        }
        "workspace" => {
            let [verb, path, rest @ ..] = a.words.as_slice() else { bail!("{USAGE}"); };
            if verb != "add" || rest.len() > 1 { bail!("{USAGE}"); }
            let path = if device.is_some() {PathBuf::from(path)} else {absolute(path)?};
            let ws = call(device, "workspaces.add_project", json!({"path":path,"workspace":rest.first()}))?;
            if a.json { println!("{}",serde_json::to_string(&ws)?); }
            else { println!("{}",ws["id"].as_str().unwrap_or_default()); }
            Ok(())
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
            let start = Start { project, agent: a.agent.clone(), model: a.model.clone(), access: a.access.clone() };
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
pub(crate) struct Start {
    pub project: Option<PathBuf>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub access: Option<String>,
}

/// Start a thread on `device` with `prompt`; its id and the turn's.
pub(crate) fn start_thread(device: Option<&str>, prompt: &str, start: Start) -> Result<(u64, String)> {
    let agent = start.agent.unwrap_or_else(|| "claude".into());
    let access = start.access.unwrap_or_else(|| "full".into());
    anyhow::ensure!(matches!(access.as_str(),"full"|"edit"|"ask"|"read_only"), "unknown access level {access}");
    let mut thread = Thread::new(start.project, agent, access);
    thread.model = start.model;
    thread.title = prompt.lines().next().unwrap_or("").chars().take(60).collect();
    let turn_id = uuid::Uuid::new_v4().to_string();
    let message: UserMessage = prompt.into();
    call(device, "threads.prompt", json!({ "thread": thread, "turn_id": turn_id, "message": message }))?;
    Ok((thread.id, turn_id))
}

/// Send `text` to thread `id` on `device`; the turn's id.
pub(crate) fn say(device: Option<&str>, id: u64, text: &str) -> Result<String> {
    let message: UserMessage = text.into();
    let turn_id = uuid::Uuid::new_v4().to_string();
    call(device, "threads.prompt", json!({ "id": id, "turn_id": turn_id, "message": message }))?;
    Ok(turn_id)
}

/// `device`'s threads, newest first, as JSON.
pub(crate) fn list(device: Option<&str>, all: bool) -> Result<Vec<Value>> {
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

pub(crate) fn state(live: &Live) -> &'static str {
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

pub(crate) fn fetch(device: Option<&str>, id: u64) -> Result<Update> {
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
pub(crate) struct Ended {
    pub reply: String,
    pub error: Option<String>,
}

/// Follow thread `id` until turn `turn_id` ends, or `limit` passes (`None`).
pub(crate) fn wait_for(device: Option<&str>, id: u64, turn_id: &str, limit: Option<std::time::Duration>) -> Result<Option<Ended>> {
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
pub(crate) fn reply(items: &[ChatItem]) -> String {
    let start = items.iter().rposition(|i| matches!(i, ChatItem::User(_))).map_or(0, |i| i + 1);
    let mut out = Vec::new();
    for item in &items[start..] {
        match item {
            ChatItem::Assistant(text) => out.push(text.clone()),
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
pub(crate) fn transcript(items: &[ChatItem]) -> String {
    let mut out = String::new();
    for item in items {
        match item {
            ChatItem::User(message) => out.push_str(&format!("› {}\n\n", message.text)),
            ChatItem::Assistant(text) => out.push_str(&format!("{text}\n\n")),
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
        Some(rest) => crate::paths::user_home().join(rest),
        None => std::env::current_dir()?.join(path),
    };
    let path = path.canonicalize().map_err(|_| anyhow!("no folder {}", path.display()))?;
    if !path.is_dir() {
        bail!("{} is not a folder", path.display());
    }
    Ok(path)
}
