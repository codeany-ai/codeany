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
    matches!(arg, "threads" | "run" | "say" | "show" | "stop" | "workspaces")
}

const USAGE: &str = "usage:
  codeany threads [--all] [--json]                 list the threads
  codeany run [options] <prompt>                   start a thread
      --project <dir>   where it works (default: this folder; on another
                        device, its own folder for the thread)
      --agent <name>    claude, codex, … (default claude)
      --model <model>   --access full|edit|ask|read_only (default full)
      --wait            wait for the reply and print it
  codeany say <thread> [--wait] <message>          send a message to a thread
  codeany show <thread> [--json]                   print a thread
  codeany stop <thread>                            stop its turn
  codeany workspaces [--json]                      list the workspaces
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
            let agent = a.agent.clone().unwrap_or_else(|| "claude".into());
            let access = a.access.clone().unwrap_or_else(|| "full".into());
            // A folder here when the thread runs here; one on the device otherwise.
            let project = match (&a.project, device) {
                (Some(p), None) => Some(absolute(p)?),
                (Some(p), Some(_)) => Some(PathBuf::from(p)),
                (None, None) => Some(std::env::current_dir()?),
                (None, Some(_)) => None,
            };
            let mut thread = Thread::new(project, agent, access);
            thread.model = a.model.clone();
            thread.title = prompt.lines().next().unwrap_or("").chars().take(60).collect();
            let turn_id = uuid::Uuid::new_v4().to_string();
            let message: UserMessage = prompt.into();
            call(device, "threads.prompt", json!({ "thread": thread, "turn_id": turn_id, "message": message }))?;
            if a.wait {
                eprintln!("thread {}", thread.id);
                wait(device, thread.id, &turn_id)
            } else {
                println!("{}", thread.id);
                Ok(())
            }
        }
        "say" => {
            let (id, rest) = a.words.split_first().ok_or_else(|| anyhow!("which thread?\n{USAGE}"))?;
            let id = thread_id(id)?;
            let message: UserMessage = text(rest, "a message")?.into();
            let turn_id = uuid::Uuid::new_v4().to_string();
            call(device, "threads.prompt", json!({ "id": id, "turn_id": turn_id, "message": message }))?;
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

fn threads(a: &Args, device: Option<&str>) -> Result<()> {
    // From scratch, the service answers with every thread's meta and state.
    let reply = call(device, "threads.changes", json!({ "epoch": "", "cursor": 0 }))?;
    let mut updates: Vec<Update> = serde_json::from_value(reply.get("updates").cloned().unwrap_or_else(|| json!([])))?;
    updates.retain(|u| u.meta.as_ref().is_some_and(|m| a.all || !m.settled));
    updates.sort_by_key(|u| std::cmp::Reverse(u.meta.as_ref().map(|m| m.updated_at).unwrap_or(0)));
    if a.json {
        let list: Vec<Value> = updates
            .iter()
            .filter_map(|u| {
                let m = u.meta.as_ref()?;
                Some(json!({
                    "id": m.id, "title": m.title, "project": m.project, "agent": m.agent,
                    "workspace": m.workspace, "archived": m.settled, "updated_at": m.updated_at,
                    "running": u.live.running, "queued": u.live.pending.len(),
                }))
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    for u in &updates {
        let Some(m) = &u.meta else { continue };
        let project = m.project.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        println!("{}  {:<8} {:<20} {}", m.id, state(&u.live), project, m.title);
    }
    Ok(())
}

fn state(live: &Live) -> &'static str {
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

fn fetch(device: Option<&str>, id: u64) -> Result<Update> {
    let value = call(device, "threads.fetch", json!({ "id": id }))?;
    if value.is_null() {
        bail!("no thread {id} there");
    }
    Ok(serde_json::from_value(value)?)
}

/// Follow thread `id` until turn `turn_id` ends; print the reply.
fn wait(device: Option<&str>, id: u64, turn_id: &str) -> Result<()> {
    let mut reported = None;
    loop {
        std::thread::sleep(std::time::Duration::from_millis(800));
        let update = fetch(device, id)?;
        if let Some(end) = update.live.ended.iter().find(|e| e.turn_id == turn_id) {
            print_reply(&update.items);
            return match &end.error {
                Some(error) => Err(anyhow!("{error}")),
                None => Ok(()),
            };
        }
        // What it is doing, once per change, on stderr.
        let now = update.live.pending.iter().find(|p| p.turn_id == turn_id).map(|p| p.state.clone());
        if now.is_some() && now != reported {
            if let Some(error) = update.live.pending.iter().find(|p| p.turn_id == turn_id).and_then(|p| p.error.clone()) {
                bail!("the message was not sent: {error}");
            }
            reported = now;
        }
    }
}

/// The agent's reply to the last message.
fn print_reply(items: &[ChatItem]) {
    let start = items.iter().rposition(|i| matches!(i, ChatItem::User(_))).map_or(0, |i| i + 1);
    for item in &items[start..] {
        match item {
            ChatItem::Assistant(text) => println!("{text}"),
            ChatItem::Error(text) => eprintln!("error: {text}"),
            _ => {}
        }
    }
}

fn print_items(items: &[ChatItem]) {
    for item in items {
        match item {
            ChatItem::User(message) => println!("› {}\n", message.text),
            ChatItem::Assistant(text) => println!("{text}\n"),
            ChatItem::Tool { title, .. } => println!("  · {title}"),
            ChatItem::Error(text) => println!("error: {text}\n"),
            ChatItem::Handoff { to_label, .. } => println!("  → {to_label}"),
            _ => {}
        }
    }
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
        Some(rest) => dirs_home().join(rest),
        None => std::env::current_dir()?.join(path),
    };
    let path = path.canonicalize().map_err(|_| anyhow!("no folder {}", path.display()))?;
    if !path.is_dir() {
        bail!("{} is not a folder", path.display());
    }
    Ok(path)
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}
