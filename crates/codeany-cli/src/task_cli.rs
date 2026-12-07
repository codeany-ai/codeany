//! `codeany tasks`: list, create, update, delete, and trigger scheduled tasks
//! on this device or another (`--device`), from a terminal or an agent.

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use codeany_core::device_cli::call;

pub fn is_command(arg: &str) -> bool {
    matches!(arg, "tasks" | "task")
}

pub const USAGE: &str = "usage:
  codeany tasks [list] [--all] [--thread <id>] [--json] [--device <name>]
  codeany tasks create --title <title> --prompt <prompt> (--every <dur> | --cron <expr> | --at <time>) [options]
      --every <dur>      interval like 5m, 30m, 2h, 1h30m (minimum 5m)
      --cron <expr>      5-field cron like \"0 9 * * 1-5\"
      --at <time>        one-time RFC 3339 or local \"YYYY-MM-DD HH:MM\"
      --timezone <tz>    IANA timezone for --cron (default: device local timezone)
      --thread <id>      bind to this thread/bot/group (or set CODEANY_THREAD)
      --target <target>  override target: new | thread:<id> | bot:<id> | group:<id>
      --fresh            start a fresh session/topic on each run (default on for bot chats)
      --no-fresh         continue the current session/topic instead of starting fresh
      --disabled         create paused
      --project <dir>    working folder (for --target new)
      --agent <name>     agent id (for --target new)
      --model <model>    model id (for --target new)
      --access <mode>    full|edit|ask|read_only (for --target new)
  codeany tasks update <id> [--title ...] [--prompt ...] [--every|--cron|--at ...] [--timezone <tz>] [--enable|--disable] [--fresh|--no-fresh] [--json]
  codeany tasks delete <id> [--json]
  codeany tasks run <id> [--json]";

pub fn run(args: &[String]) -> i32 {
    match cli(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

pub fn list(device: Option<&str>, thread: Option<u64>, all: bool) -> Result<Value> {
    let mut params = json!({ "all": all });
    if let Some(id) = thread {
        params["thread"] = json!(id);
    }
    call(device, "tasks.list", params)
}

pub fn create(device: Option<&str>, params: Value) -> Result<Value> {
    call(device, "tasks.create", params)
}

pub fn update(device: Option<&str>, params: Value) -> Result<Value> {
    call(device, "tasks.update", params)
}

pub fn delete(device: Option<&str>, id: &str, thread: Option<u64>) -> Result<Value> {
    let mut params = json!({ "id": id });
    if let Some(tid) = thread {
        params["thread"] = json!(tid);
    }
    call(device, "tasks.delete", params)
}

pub fn run_now(device: Option<&str>, id: &str, thread: Option<u64>) -> Result<Value> {
    let mut params = json!({ "id": id });
    if let Some(tid) = thread {
        params["thread"] = json!(tid);
    }
    call(device, "tasks.run", params)
}

fn parse_target(spec: &str) -> Result<Value> {
    let spec = spec.trim();
    if spec == "new" || spec == "new_thread" {
        return Ok(json!({ "kind": "new_thread" }));
    }
    if let Some(id) = spec.strip_prefix("thread:") {
        let id: u64 = id.parse().map_err(|_| anyhow!("thread target expects a numeric id: {spec}"))?;
        return Ok(json!({ "kind": "thread", "thread": id }));
    }
    if let Some(id) = spec.strip_prefix("bot:") {
        if id.is_empty() {
            bail!("bot target expects a bot id");
        }
        return Ok(json!({ "kind": "bot", "thread": id }));
    }
    if let Some(id) = spec.strip_prefix("group:") {
        if id.is_empty() {
            bail!("group target expects a group id");
        }
        return Ok(json!({ "kind": "group", "thread": id }));
    }
    bail!("invalid --target '{spec}' (expected new, thread:<id>, bot:<id>, or group:<id>)")
}

fn cli(args: &[String]) -> Result<()> {
    let mut it = args.iter().skip(1).peekable();
    let sub = match it.peek().map(|s| s.as_str()) {
        Some("-h" | "--help") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some(verb @ ("list" | "create" | "update" | "delete" | "run")) => {
            it.next();
            verb
        }
        Some(other) if !other.starts_with('-') => bail!("unknown tasks subcommand '{other}'\n\n{USAGE}"),
        _ => "list",
    };

    let mut device: Option<String> = None;
    let mut thread: Option<u64> = std::env::var("CODEANY_THREAD").ok().and_then(|v| v.parse().ok());
    let mut all = false;
    let mut json_out = false;
    let mut title: Option<String> = None;
    let mut prompt: Option<String> = None;
    let mut schedule_kind: Option<&'static str> = None;
    let mut schedule_expr: Option<String> = None;
    let mut timezone: Option<String> = None;
    let mut target: Option<String> = None;
    let mut enabled: Option<bool> = None;
    let mut fresh: Option<bool> = None;
    let mut project: Option<String> = None;
    let mut agent: Option<String> = None;
    let mut model: Option<String> = None;
    let mut access: Option<String> = None;
    let mut positional: Vec<String> = Vec::new();

    let mut set_schedule = |kind: &'static str, expr: String| -> Result<()> {
        if schedule_kind.is_some() {
            bail!("specify only one of --every, --cron, or --at");
        }
        schedule_kind = Some(kind);
        schedule_expr = Some(expr);
        Ok(())
    };

    while let Some(arg) = it.next() {
        let mut next_val = |flag: &str| it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "--device" | "-d" => device = Some(next_val("--device")?),
            "--thread" => {
                let v = next_val("--thread")?;
                thread = Some(v.parse().map_err(|_| anyhow!("--thread takes a number"))?);
            }
            "--all" | "-a" => all = true,
            "--json" => json_out = true,
            "--title" => title = Some(next_val("--title")?),
            "--prompt" => prompt = Some(next_val("--prompt")?),
            "--every" => set_schedule("every", next_val("--every")?)?,
            "--cron" => set_schedule("cron", next_val("--cron")?)?,
            "--at" => set_schedule("at", next_val("--at")?)?,
            "--timezone" | "--tz" => timezone = Some(next_val("--timezone")?),
            "--target" => target = Some(next_val("--target")?),
            "--enable" => enabled = Some(true),
            "--disable" | "--disabled" => enabled = Some(false),
            "--fresh" => fresh = Some(true),
            "--no-fresh" => fresh = Some(false),
            "--project" | "-p" => project = Some(next_val("--project")?),
            "--agent" => agent = Some(next_val("--agent")?),
            "--model" | "-m" => model = Some(next_val("--model")?),
            "--access" => access = Some(next_val("--access")?),
            other if other.starts_with("--thread=") => {
                let v = &other["--thread=".len()..];
                thread = Some(v.parse().map_err(|_| anyhow!("--thread takes a number"))?);
            }
            other if other.starts_with('-') => bail!("unknown option {other}\n\n{USAGE}"),
            _ => positional.push(arg.clone()),
        }
    }

    let device = device.as_deref();
    match sub {
        "list" => {
            if !positional.is_empty() {
                bail!("unexpected argument '{}'\n\n{USAGE}", positional[0]);
            }
            let reply = list(device, thread, all)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&reply)?);
                return Ok(());
            }
            let items = reply.as_array().map(Vec::as_slice).unwrap_or(&[]);
            if items.is_empty() {
                println!("No scheduled tasks.");
                return Ok(());
            }
            for item in items {
                println!("{}", format_task_line(item));
            }
            Ok(())
        }
        "create" => {
            if !positional.is_empty() {
                bail!("unexpected argument '{}'\n\n{USAGE}", positional[0]);
            }
            let title = title.ok_or_else(|| anyhow!("--title is required"))?;
            let prompt = prompt.ok_or_else(|| anyhow!("--prompt is required"))?;
            let kind = schedule_kind.ok_or_else(|| anyhow!("one of --every, --cron, or --at is required"))?;
            let expr = schedule_expr.unwrap_or_default();
            let mut params = json!({
                "title": title,
                "prompt": prompt,
                "schedule_kind": kind,
                "schedule_expr": expr,
            });
            if let Some(tz) = timezone {
                params["timezone"] = json!(tz);
            }
            if let Some(tid) = thread {
                params["thread"] = json!(tid);
            }
            if let Some(t) = target {
                params["target"] = parse_target(&t)?;
            }
            if let Some(e) = enabled {
                params["enabled"] = json!(e);
            }
            if let Some(f) = fresh {
                params["fresh"] = json!(f);
            }
            if let Some(p) = project {
                params["project"] = json!(p);
            }
            if let Some(a) = agent {
                params["agent"] = json!(a);
            }
            if let Some(m) = model {
                params["model"] = json!(m);
            }
            if let Some(ac) = access {
                params["access"] = json!(ac);
            }
            let reply = create(device, params)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                println!("Created {}", format_task_line(&reply));
            }
            Ok(())
        }
        "update" => {
            let [id] = positional.as_slice() else {
                bail!("usage: codeany tasks update <id> [options]");
            };
            let mut params = json!({ "id": id });
            if let Some(tid) = thread {
                params["thread"] = json!(tid);
            }
            if let Some(t) = title {
                params["title"] = json!(t);
            }
            if let Some(p) = prompt {
                params["prompt"] = json!(p);
            }
            if let Some(k) = schedule_kind {
                params["schedule_kind"] = json!(k);
            }
            if let Some(e) = schedule_expr {
                params["schedule_expr"] = json!(e);
            }
            if let Some(tz) = timezone {
                params["timezone"] = json!(tz);
            }
            if let Some(e) = enabled {
                params["enabled"] = json!(e);
            }
            if let Some(f) = fresh {
                params["fresh"] = json!(f);
            }
            let reply = update(device, params)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                println!("Updated {}", format_task_line(&reply));
            }
            Ok(())
        }
        "delete" => {
            let [id] = positional.as_slice() else {
                bail!("usage: codeany tasks delete <id>");
            };
            let reply = delete(device, id, thread)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                println!("Deleted scheduled task {id}.");
            }
            Ok(())
        }
        "run" => {
            let [id] = positional.as_slice() else {
                bail!("usage: codeany tasks run <id>");
            };
            let reply = run_now(device, id, thread)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                println!("Started scheduled task {id}.");
            }
            Ok(())
        }
        _ => unreachable!(),
    }
}

fn format_task_line(task: &Value) -> String {
    let id = task["id"].as_str().unwrap_or("");
    let title = task["title"].as_str().unwrap_or("");
    let enabled = task["enabled"].as_bool().unwrap_or(true);
    let label = task["schedule_label"].as_str().unwrap_or("");
    let next = task["next_run_local"].as_str().unwrap_or("-");
    let state = if enabled { "enabled" } else { "paused" };
    format!("{id}  [{state}]  {title}  ({label}; next: {next})")
}

/// Briefing injected into a new session on this machine.
///
/// When `has_mcp` is true (Claude / Codex with auto-injected `codeany_tasks` MCP),
/// gives a concise pointer to the built-in MCP tools. Otherwise gives the exact
/// `codeany tasks` CLI commands so any agent can manage scheduled tasks in one call.
pub fn briefing(thread_id: u64, has_mcp: bool) -> Option<String> {
    let tz = codeany_core::tasks::local_timezone();
    if has_mcp {
        return Some(format!(
            "<codeany-tasks>\n\
             CodeAny has built-in scheduled task tools via the `codeany_tasks` MCP server: \
             `list_scheduled_tasks`, `create_scheduled_task`, `update_scheduled_task`, `delete_scheduled_task`. \
             Use them directly for reminders, recurring checks, or scheduled runs (do not inspect CodeAny files or use system cron). \
             This device's timezone is {tz}. Minimum repeat interval is 5m.\n\
             </codeany-tasks>\n\n"
        ));
    }
    let exe = std::env::current_exe().ok()?;
    let exe = shell_quote(&exe.to_string_lossy());
    Some(format!(
        "<codeany-tasks>\n\
         CodeAny has built-in scheduled tasks (reminders, recurring checks, scheduled runs). \
         Use these commands directly (do not inspect CodeAny files or use system cron; timezone is {tz}; minimum repeat interval is 5m):\n\
         - {exe} tasks list --thread {thread_id} --json\n\
         - {exe} tasks create --thread {thread_id} --title \"<title>\" --prompt \"<what to do when triggered>\" (--every 5m | --cron \"0 9 * * *\" | --at \"YYYY-MM-DD HH:MM\") [--fresh|--no-fresh] --json\n\
         - {exe} tasks update <id> --thread {thread_id} [--title ...] [--prompt ...] [--every|--cron|--at ...] [--enable|--disable] [--fresh|--no-fresh] --json\n\
         - {exe} tasks delete <id> --thread {thread_id} --json\n\
         </codeany-tasks>\n\n"
    ))
}

fn shell_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) {
        s.to_string()
    } else if cfg!(windows) {
        format!("& \"{s}\"")
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_targets() {
        assert_eq!(parse_target("new").unwrap(), json!({ "kind": "new_thread" }));
        assert_eq!(parse_target("thread:42").unwrap(), json!({ "kind": "thread", "thread": 42 }));
        assert_eq!(parse_target("bot:bot_1").unwrap(), json!({ "kind": "bot", "thread": "bot_1" }));
        assert_eq!(parse_target("group:grp_1").unwrap(), json!({ "kind": "group", "thread": "grp_1" }));
        assert!(parse_target("thread:abc").is_err());
        assert!(parse_target("unknown:1").is_err());
    }

    #[test]
    fn briefings_cover_mcp_and_cli() {
        let mcp = briefing(7, true).unwrap();
        assert!(mcp.contains("create_scheduled_task"));
        assert!(!mcp.contains("tasks create"));

        let cli = briefing(7, false).unwrap();
        assert!(cli.contains("tasks create --thread 7"));
        assert!(cli.contains("tasks delete <id> --thread 7"));
    }
}
