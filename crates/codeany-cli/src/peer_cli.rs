//! `codeany peers`, `codeany ask`, `codeany bots`, `codeany groups`:
//! universal CLI for agent-to-agent private messaging and bot/group management —
//! works for EVERY agent protocol including ACP (Antigravity), Cursor, Gemini,
//! Claude Code, and Codex.

use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

pub fn is_command(arg: &str) -> bool {
    matches!(arg, "peers" | "ask" | "bots" | "bot" | "groups" | "group")
}

pub const USAGE: &str = "usage:
  codeany peers [--device <name>]
  codeany ask <target> [--from <name>] [--thread <id>] [--context <text>] [--no-wait] <message>
  codeany bots [list] [--device <name>]
  codeany bots create --name <name> [--description <text>] [--instructions <text>] [--agent <id>] [--model <id>] [--access full|edit|ask|read_only] [--avatar <emoji>]
  codeany bots update <bot_name_or_id> [--name <name>] [--description <text>] [--instructions <text>] [--agent <id>] [--model <id>] [--access <mode>] [--avatar <emoji>]
  codeany bots delete <bot_name_or_id>
  codeany groups [list] [--device <name>]
  codeany groups create --name <name> --bots <b1,b2,...> [--description <text>] [--rules <text>] [--lead <bot>] [--folder <path>]
  codeany groups add <bot_name_or_id> [--group <group_name_or_id>] [--thread <id>]
  codeany groups remove <bot_name_or_id> [--group <group_name_or_id>] [--thread <id>]
  codeany groups update [--group <group_name_or_id>] [--thread <id>] [--name <name>] [--description <text>] [--rules <text>] [--lead <bot>] [--folder <path>]";

pub fn run(args: &[String]) -> i32 {
    match cli(args) {
        Ok(output) => {
            if !output.is_empty() {
                println!("{output}");
            }
            0
        }
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

fn cli(args: &[String]) -> Result<String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        bail!("{USAGE}");
    };
    match cmd {
        "peers" | "ask" => cli_peer(cmd, &args[1..]),
        "bots" | "bot" => cli_bots(&args[1..]),
        "groups" | "group" => cli_groups(&args[1..]),
        other => bail!("unknown command {other}\n\n{USAGE}"),
    }
}

fn cli_peer(cmd: &str, rest: &[String]) -> Result<String> {
    let mut it = rest.iter();
    let mut device: Option<String> = None;
    let mut from: Option<String> = std::env::var("AGC_FROM_AGENT").ok().filter(|v| !v.trim().is_empty());
    let mut thread: Option<u64> = std::env::var("CODEANY_THREAD").ok().and_then(|v| v.parse().ok());
    let mut context: Option<String> = None;
    let mut project: Option<PathBuf> = None;
    let mut wait = true;
    let mut words: Vec<String> = Vec::new();

    while let Some(arg) = it.next() {
        let mut next_val = |flag: &str| it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => return Ok(USAGE.to_string()),
            "--device" | "-d" => device = Some(next_val("--device")?),
            "--from" => from = Some(next_val("--from")?),
            "--thread" => {
                let raw = next_val("--thread")?;
                thread = Some(raw.parse().map_err(|_| anyhow!("invalid --thread: {raw}"))?);
            }
            "--context" => context = Some(next_val("--context")?),
            "--project" | "-p" => project = Some(PathBuf::from(next_val("--project")?)),
            "--no-wait" => wait = false,
            "--wait" => wait = true,
            "--" => {
                words.extend(it.by_ref().cloned());
                break;
            }
            other if other.starts_with("--thread=") => {
                let raw = &other["--thread=".len()..];
                thread = Some(raw.parse().map_err(|_| anyhow!("invalid --thread: {raw}"))?);
            }
            other if other.starts_with("--from=") => {
                from = Some(other["--from=".len()..].to_string());
            }
            other if other.starts_with('-') => bail!("unknown option {other}\n\n{USAGE}"),
            _ => words.push(arg.clone()),
        }
    }

    match cmd {
        "peers" => crate::peer_ops::list_peers_tool(device.as_deref()),
        "ask" => {
            if words.len() < 2 {
                bail!("usage: codeany ask <target> [--from <name>] [--thread <id>] <message>");
            }
            let target = &words[0];
            let query = words[1..].join(" ");
            crate::peer_ops::ask_peer_direct(
                device.as_deref(),
                target,
                &query,
                context.as_deref(),
                project,
                wait,
                thread,
                from.as_deref(),
            )
        }
        _ => unreachable!(),
    }
}

fn cli_bots(rest: &[String]) -> Result<String> {
    let mut it = rest.iter().peekable();
    let sub = match it.peek().map(|s| s.as_str()) {
        Some("-h" | "--help") => return Ok(USAGE.to_string()),
        Some(verb @ ("list" | "show" | "create" | "update" | "delete" | "say" | "memory")) => {
            it.next();
            verb
        }
        Some(other) if !other.starts_with('-') => bail!("unknown bots subcommand '{other}'\n\n{USAGE}"),
        _ => "list",
    };

    let mut device: Option<String> = None;
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut instructions: Option<String> = None;
    let mut agent: Option<String> = None;
    let mut model: Option<String> = None;
    let mut access: Option<String> = None;
    let mut avatar: Option<String> = None;
    let mut words: Vec<String> = Vec::new();

    while let Some(arg) = it.next() {
        let mut next_val = |flag: &str| it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => return Ok(USAGE.to_string()),
            "--device" | "-d" => device = Some(next_val("--device")?),
            "--name" => name = Some(next_val("--name")?),
            "--description" | "--desc" => description = Some(next_val("--description")?),
            "--instructions" | "--prompt" => instructions = Some(next_val("--instructions")?),
            "--agent" => agent = Some(next_val("--agent")?),
            "--model" | "-m" => model = Some(next_val("--model")?),
            "--access" => access = Some(next_val("--access")?),
            "--avatar" => avatar = Some(next_val("--avatar")?),
            other if other.starts_with('-') => bail!("unknown option {other}\n\n{USAGE}"),
            _ => words.push(arg.clone()),
        }
    }

    match sub {
        "list" => crate::peer_ops::list_peers_tool(device.as_deref()),
        "show" => {
            let bot = words.first().cloned().ok_or_else(|| anyhow!("bot name or id is required"))?;
            crate::peer_ops::show_bot_tool(device.as_deref(), &bot)
        }
        "say" => {
            let (bot, msg_words) = words.split_first().ok_or_else(|| anyhow!("usage: codeany bots say <bot> <message>"))?;
            if msg_words.is_empty() {
                bail!("message is required");
            }
            crate::peer_ops::say_bot_tool(device.as_deref(), bot, &msg_words.join(" "))
        }
        "memory" => {
            let (bot, rest_words) = words.split_first().ok_or_else(|| anyhow!("usage: codeany bots memory <bot> [set <content>]"))?;
            if rest_words.first().map(String::as_str) == Some("set") {
                let content = rest_words[1..].join(" ");
                crate::peer_ops::bot_memory_set_tool(device.as_deref(), bot, &content)
            } else {
                crate::peer_ops::bot_memory_get_tool(device.as_deref(), bot)
            }
        }
        "create" => {
            let final_name = name.or_else(|| words.first().cloned());
            let mut params = json!({});
            if let Some(v) = final_name { params["name"] = json!(v); }
            if let Some(v) = description { params["description"] = json!(v); }
            if let Some(v) = instructions { params["instructions"] = json!(v); }
            if let Some(v) = agent { params["agent"] = json!(v); }
            if let Some(v) = model { params["model"] = json!(v); }
            if let Some(v) = access { params["access"] = json!(v); }
            if let Some(v) = avatar { params["avatar"] = json!(v); }
            crate::peer_ops::create_bot_tool(device.as_deref(), &params)
        }
        "update" => {
            let bot = words.first().cloned().ok_or_else(|| anyhow!("bot name or id is required"))?;
            let mut params = json!({ "bot": bot });
            if let Some(v) = name { params["name"] = json!(v); }
            if let Some(v) = description { params["description"] = json!(v); }
            if let Some(v) = instructions { params["instructions"] = json!(v); }
            if let Some(v) = agent { params["agent"] = json!(v); }
            if let Some(v) = model { params["model"] = json!(v); }
            if let Some(v) = access { params["access"] = json!(v); }
            if let Some(v) = avatar { params["avatar"] = json!(v); }
            crate::peer_ops::update_bot_tool(device.as_deref(), &params)
        }
        "delete" => {
            let bot = words.first().cloned().ok_or_else(|| anyhow!("bot name or id is required"))?;
            crate::peer_ops::delete_bot_tool(device.as_deref(), &json!({ "bot": bot }))
        }
        _ => unreachable!(),
    }
}

fn cli_groups(rest: &[String]) -> Result<String> {
    let mut it = rest.iter().peekable();
    let sub = match it.peek().map(|s| s.as_str()) {
        Some("-h" | "--help") => return Ok(USAGE.to_string()),
        Some(verb @ ("list" | "show" | "create" | "add" | "remove" | "update" | "say" | "stop")) => {
            it.next();
            verb
        }
        Some(other) if !other.starts_with('-') => bail!("unknown groups subcommand '{other}'\n\n{USAGE}"),
        _ => "list",
    };

    let mut device: Option<String> = None;
    let mut thread: Option<u64> = std::env::var("CODEANY_THREAD").ok().and_then(|v| v.parse().ok());
    let mut group: Option<String> = None;
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut rules: Option<String> = None;
    let mut lead: Option<String> = None;
    let mut folder: Option<String> = None;
    let mut bots_list: Vec<String> = Vec::new();
    let mut words: Vec<String> = Vec::new();

    while let Some(arg) = it.next() {
        let mut next_val = |flag: &str| it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => return Ok(USAGE.to_string()),
            "--device" | "-d" => device = Some(next_val("--device")?),
            "--thread" => {
                let raw = next_val("--thread")?;
                thread = Some(raw.parse().map_err(|_| anyhow!("invalid --thread: {raw}"))?);
            }
            "--group" | "-g" => group = Some(next_val("--group")?),
            "--name" => name = Some(next_val("--name")?),
            "--description" | "--desc" => description = Some(next_val("--description")?),
            "--rules" => rules = Some(next_val("--rules")?),
            "--lead" => lead = Some(next_val("--lead")?),
            "--folder" | "--project" | "-p" => folder = Some(next_val("--folder")?),
            "--bots" => {
                let raw = next_val("--bots")?;
                for part in raw.split([',', '，']) {
                    let s = part.trim();
                    if !s.is_empty() {
                        bots_list.push(s.to_string());
                    }
                }
            }
            other if other.starts_with("--thread=") => {
                let raw = &other["--thread=".len()..];
                thread = Some(raw.parse().map_err(|_| anyhow!("invalid --thread: {raw}"))?);
            }
            other if other.starts_with('-') => bail!("unknown option {other}\n\n{USAGE}"),
            _ => words.push(arg.clone()),
        }
    }

    match sub {
        "list" => crate::peer_ops::list_groups_tool(device.as_deref()),
        "show" => crate::peer_ops::show_group_tool(
            device.as_deref(),
            group.as_deref().or(words.first().map(String::as_str)),
            thread,
        ),
        "say" => {
            let (target_group, message) = if let Some(ref g) = group {
                (Some(g.as_str()), words.join(" "))
            } else {
                let (g, msg) = words.split_first().ok_or_else(|| anyhow!("usage: codeany groups say <group> <message>"))?;
                (Some(g.as_str()), msg.join(" "))
            };
            if message.trim().is_empty() {
                bail!("message is required");
            }
            crate::peer_ops::say_group_tool(device.as_deref(), target_group, thread, &message)
        }
        "stop" => crate::peer_ops::stop_group_tool(
            device.as_deref(),
            group.as_deref().or(words.first().map(String::as_str)),
            thread,
        ),
        "create" => {
            let final_name = name.or_else(|| words.first().cloned());
            let mut params = json!({ "bots": Value::Array(bots_list.into_iter().map(Value::String).collect()) });
            if let Some(v) = final_name { params["name"] = json!(v); }
            if let Some(v) = description { params["description"] = json!(v); }
            if let Some(v) = rules { params["rules"] = json!(v); }
            if let Some(v) = lead { params["lead"] = json!(v); }
            if let Some(v) = folder { params["folder"] = json!(v); }
            crate::peer_ops::create_group_tool(device.as_deref(), &params)
        }
        "add" | "remove" => {
            let bot = words.first().cloned().ok_or_else(|| anyhow!("bot name or id is required"))?;
            let mut params = json!({ "bot": bot });
            if let Some(g) = group.or_else(|| words.get(1).cloned()) {
                params["group"] = json!(g);
            }
            crate::peer_ops::mutate_group_member_tool(device.as_deref(), &params, thread, sub == "add")
        }
        "update" => {
            let mut params = json!({});
            if let Some(g) = group.or_else(|| words.first().cloned()) {
                params["group"] = json!(g);
            }
            if let Some(v) = name { params["name"] = json!(v); }
            if let Some(v) = description { params["description"] = json!(v); }
            if let Some(v) = rules { params["rules"] = json!(v); }
            if let Some(v) = lead { params["lead"] = json!(v); }
            if let Some(v) = folder { params["folder"] = json!(v); }
            crate::peer_ops::update_group_tool(device.as_deref(), &params, thread)
        }
        _ => unreachable!(),
    }
}

/// Session-opening briefing telling ANY agent (Claude/Codex via MCP, or
/// Antigravity/ACP/Cursor/Gemini via CLI) how to privately message peers AND
/// create/edit bots and manage group chats.
pub fn briefing(thread_id: u64, from_name: &str, has_mcp: bool) -> Option<String> {
    if has_mcp {
        return Some(format!(
            "<codeany-peers>\n\
             CodeAny exposes built-in peer messaging and bot/group management MCP tools:\n\
             - Private messages: `list_peers`, `ask_peer` (delivers directly to a bot's private chat and renders an interactive card here; never use `codeany say` on bot chats).\n\
             - Manage bots: `create_bot`, `update_bot`, `delete_bot`.\n\
             - Manage groups: `list_groups`, `create_group`, `add_bot_to_group`, `remove_bot_from_group`, `update_group` (omit `group` to target the current group chat).\n\
             </codeany-peers>\n\n"
        ));
    }
    let exe = std::env::current_exe().ok()?;
    let exe = shell_quote(&exe.to_string_lossy());
    let env_prefix = std::env::var_os("CODEANY_HOME")
        .map(|h| format!("CODEANY_HOME={} ", shell_quote(&h.to_string_lossy())))
        .unwrap_or_default();
    let from_q = shell_quote(from_name);
    Some(format!(
        "<codeany-peers>\n\
         You have built-in commands for private peer messaging and managing CodeAny bots & group chats:\n\
         - List bots & agents: {env_prefix}{exe} peers\n\
         - Send private message to a bot/agent: {env_prefix}{exe} ask \"<bot_name>\" --thread {thread_id} --from {from_q} \"<message>\"\n\
         - Create a bot: {env_prefix}{exe} bots create --name \"<name>\" --description \"<desc>\" [--instructions \"<persona>\"] [--agent codex|claude|antigravity] [--access full|edit]\n\
         - Edit a bot: {env_prefix}{exe} bots update \"<bot_name>\" [--name ...] [--description ...] [--instructions ...] [--agent ...] [--access ...]\n\
         - Delete a bot: {env_prefix}{exe} bots delete \"<bot_name>\"\n\
         - List groups: {env_prefix}{exe} groups list\n\
         - Create a group: {env_prefix}{exe} groups create --name \"<group_name>\" --bots \"<bot1>,<bot2>\" [--lead \"<bot1>\"] [--rules \"<rules>\"]\n\
         - Add/remove a bot in a group (omit `--group` to target the current group): {env_prefix}{exe} groups add \"<bot_name>\" --thread {thread_id} [--group \"<group_name>\"]\n\
         - Remove a bot from a group: {env_prefix}{exe} groups remove \"<bot_name>\" --thread {thread_id} [--group \"<group_name>\"]\n\
         - Update group settings: {env_prefix}{exe} groups update --thread {thread_id} [--group \"<group_name>\"] [--name ...] [--rules ...] [--lead \"<bot_name>\"]\n\
         Always use these commands (NEVER use `codeany say` on bot chats or edit CodeAny files directly).\n\
         </codeany-peers>\n\n"
    ))
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) {
        s.to_string()
    } else if cfg!(windows) {
        format!("\"{}\"", s.replace('"', r#"\""#))
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn briefings_cover_mcp_and_acp_cli() {
        let mcp = briefing(42, "阿强", true).unwrap();
        assert!(mcp.contains("ask_peer"));
        assert!(mcp.contains("create_bot"));
        assert!(mcp.contains("add_bot_to_group"));

        let cli = briefing(42, "阿狸", false).unwrap();
        assert!(cli.contains("peers"));
        assert!(cli.contains("ask "));
        assert!(cli.contains("bots create"));
        assert!(cli.contains("groups add"));
        assert!(cli.contains("--thread 42"));
        assert!(cli.contains("阿狸"));
    }
}
