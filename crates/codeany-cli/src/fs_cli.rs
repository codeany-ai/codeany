//! `codeany fs`: local and cross-device filesystem operations (`ls`, `read`,
//! `write`, `edit`, `stat`, `search`, `mkdir`, `rm`) over `codeany-core`.

use std::io::Read as _;

use anyhow::{Result, anyhow, bail};
use codeany_core::device_cli::call;
use serde_json::{Value, json};

pub fn is_command(arg: &str) -> bool {
    arg == "fs"
}

pub const USAGE: &str = "usage:
  codeany fs ls [path] [--all] [--device <name>] [--json]
  codeany fs stat <path> [--device <name>] [--json]
  codeany fs read <path> [--offset <line>] [--limit <lines>] [--device <name>] [--json]
  codeany fs write <path> (--content <text> | --stdin) [--append] [--device <name>] [--json]
  codeany fs edit <path> --old <text> --new <text> [--all] [--device <name>] [--json]
  codeany fs search <pattern> [path] [--regex] [--ignore-case] [--limit <n>] [--device <name>] [--json]
  codeany fs mkdir <path> [--device <name>] [--json]
  codeany fs rm <path> [--recursive] [--device <name>] [--json]";

pub fn run(args: &[String]) -> i32 {
    match cli(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

pub fn call_op(device: Option<&str>, op: &str, params: Value) -> Result<Value> {
    let method = match op {
        "ls" | "list" => "fs.ls",
        "stat" => "fs.stat",
        "read" => "fs.read",
        "write" => "fs.write",
        "edit" => "fs.edit",
        "search" | "grep" => "fs.search",
        "mkdir" => "fs.mkdir",
        "rm" | "remove" => "fs.rm",
        other => bail!("unknown fs operation `{other}`"),
    };
    call(device, method, params)
}

fn cli(args: &[String]) -> Result<()> {
    let sub = args.get(1).map(String::as_str).unwrap_or("help");
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{USAGE}");
        return Ok(());
    }
    let rest = if args.len() > 2 { &args[2..] } else { &[] };
    let mut device: Option<String> = None;
    let mut want_json = false;
    let mut all = false;
    let mut recursive = false;
    let mut append = false;
    let mut use_stdin = false;
    let mut regex = false;
    let mut ignore_case = false;
    let mut offset: Option<u64> = None;
    let mut limit: Option<u64> = None;
    let mut content: Option<String> = None;
    let mut old: Option<String> = None;
    let mut new: Option<String> = None;
    let mut pos = Vec::new();

    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().cloned().ok_or_else(|| anyhow!("{name} needs a value"));
        match arg.as_str() {
            "--device" | "-d" => device = Some(val("--device")?),
            "--json" => want_json = true,
            "--all" | "-a" => all = true,
            "--recursive" | "-r" => recursive = true,
            "--append" => append = true,
            "--stdin" => use_stdin = true,
            "--regex" => regex = true,
            "--ignore-case" | "-i" => ignore_case = true,
            "--offset" => offset = Some(val("--offset")?.parse()?),
            "--limit" => limit = Some(val("--limit")?.parse()?),
            "--content" => content = Some(val("--content")?),
            "--old" => old = Some(val("--old")?),
            "--new" => new = Some(val("--new")?),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            s if s.starts_with('-') => bail!("unknown flag `{s}`\n\n{USAGE}"),
            s => pos.push(s.to_string()),
        }
    }

    let params = match sub {
        "ls" | "list" => json!({
            "path": pos.first().cloned(),
            "all": all,
        }),
        "stat" => json!({
            "path": pos.first().ok_or_else(|| anyhow!("path is required"))?,
        }),
        "read" => json!({
            "path": pos.first().ok_or_else(|| anyhow!("path is required"))?,
            "offset": offset,
            "limit": limit,
        }),
        "write" => {
            let path = pos.first().ok_or_else(|| anyhow!("path is required"))?;
            let text = if use_stdin {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            } else {
                content.ok_or_else(|| anyhow!("--content or --stdin is required"))?
            };
            json!({
                "path": path,
                "content": text,
                "append": append,
            })
        }
        "edit" => json!({
            "path": pos.first().ok_or_else(|| anyhow!("path is required"))?,
            "old": old.ok_or_else(|| anyhow!("--old is required"))?,
            "new": new.ok_or_else(|| anyhow!("--new is required"))?,
            "all": all,
        }),
        "search" | "grep" => json!({
            "pattern": pos.first().ok_or_else(|| anyhow!("pattern is required"))?,
            "path": pos.get(1).cloned(),
            "regex": regex,
            "ignore_case": ignore_case,
            "limit": limit,
        }),
        "mkdir" => json!({
            "path": pos.first().ok_or_else(|| anyhow!("path is required"))?,
        }),
        "rm" | "remove" => json!({
            "path": pos.first().ok_or_else(|| anyhow!("path is required"))?,
            "recursive": recursive,
        }),
        other => bail!("unknown fs subcommand `{other}`\n\n{USAGE}"),
    };

    let reply = call_op(device.as_deref(), sub, params)?;
    if want_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
        return Ok(());
    }
    match sub {
        "ls" | "list" => {
            for e in reply["entries"].as_array().into_iter().flatten() {
                let kind = e["kind"].as_str().unwrap_or("file");
                let name = e["name"].as_str().unwrap_or("");
                let suffix = if matches!(kind, "dir" | "symlink_dir") { "/" } else { "" };
                println!("{name}{suffix}");
            }
        }
        "read" => {
            print!("{}", reply["content"].as_str().unwrap_or(""));
            if !reply["content"].as_str().unwrap_or("").ends_with('\n') {
                println!();
            }
        }
        "search" | "grep" => {
            for m in reply["matches"].as_array().into_iter().flatten() {
                println!(
                    "{}:{}: {}",
                    m["path"].as_str().unwrap_or(""),
                    m["line"].as_u64().unwrap_or(0),
                    m["text"].as_str().unwrap_or("")
                );
            }
        }
        _ => println!("{}", serde_json::to_string_pretty(&reply)?),
    }
    Ok(())
}
