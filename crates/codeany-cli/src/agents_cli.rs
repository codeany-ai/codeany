//! `codeany agents` and `codeany usage`: inspect installed agents, models,
//! connectivity tests, and token/cost usage snapshots on this or another device.

use anyhow::{Result, anyhow, bail};
use codeany_core::device_cli::call;
use serde_json::{Value, json};

pub fn is_command(arg: &str) -> bool {
    matches!(arg, "agents" | "agent" | "usage")
}

pub const USAGE: &str = "usage:
  codeany agents list [--device <name>] [--json]
  codeany agents models <agent> [--device <name>] [--json]
  codeany agents test <agent> [--device <name>] [--json]
  codeany usage [--device <name>] [--force] [--json]";

pub fn run(args: &[String]) -> i32 {
    match cli(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

pub fn list_agents(device: Option<&str>) -> Result<Value> {
    call(device, "agents.list", json!({}))
}

pub fn list_models(device: Option<&str>, agent: &str) -> Result<Value> {
    call(device, "agents.models", json!({ "agent": agent }))
}

pub fn test_agent(device: Option<&str>, agent: &str) -> Result<Value> {
    call(device, "agents.test", json!({ "agent": agent }))
}

pub fn usage_snapshot(device: Option<&str>, force: bool) -> Result<Value> {
    call(
        device,
        "usage.snapshot",
        json!({ "enabled_agents": [], "force": force }),
    )
}

fn cli(args: &[String]) -> Result<()> {
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let mut device: Option<String> = None;
    let mut want_json = false;
    let mut force = false;
    let mut pos = Vec::new();

    let start_ix = if cmd == "usage" { 1 } else { 2 };
    let sub = if cmd == "usage" {
        "usage"
    } else {
        args.get(1).map(String::as_str).unwrap_or("list")
    };
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{USAGE}");
        return Ok(());
    }
    let rest = if args.len() > start_ix { &args[start_ix..] } else { &[] };
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--device" | "-d" => {
                device = Some(it.next().cloned().ok_or_else(|| anyhow!("--device needs a value"))?);
            }
            "--json" => want_json = true,
            "--force" => force = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            s if s.starts_with('-') => bail!("unknown flag `{s}`\n\n{USAGE}"),
            s => pos.push(s.to_string()),
        }
    }

    match sub {
        "usage" => {
            let snap = usage_snapshot(device.as_deref(), force)?;
            println!("{}", serde_json::to_string_pretty(&snap)?);
        }
        "list" | "ls" => {
            let reply = list_agents(device.as_deref())?;
            if want_json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                for a in reply.as_array().into_iter().flatten() {
                    let id = a["id"].as_str().unwrap_or("");
                    let name = a["name"].as_str().unwrap_or("");
                    let status = a["status"].as_str().unwrap_or("");
                    let version = a["version"].as_str().unwrap_or("");
                    let caps = a["capabilities"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .unwrap_or_default();
                    let caps_s = if caps.is_empty() { String::new() } else { format!(" [{caps}]") };
                    println!("{id:<14} {status:<12} {name} {version}{caps_s}");
                }
            }
        }
        "models" => {
            let agent = pos.first().ok_or_else(|| anyhow!("agent id is required"))?;
            let reply = list_models(device.as_deref(), agent)?;
            if want_json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                for m in reply.as_array().into_iter().flatten() {
                    let id = m["id"].as_str().unwrap_or("");
                    let name = m["name"].as_str().unwrap_or("");
                    let def = if m["default"].as_bool().unwrap_or(false) { " (default)" } else { "" };
                    println!("{id:<32} {name}{def}");
                }
            }
        }
        "test" => {
            let agent = pos.first().ok_or_else(|| anyhow!("agent id is required"))?;
            let reply = test_agent(device.as_deref(), agent)?;
            println!("{}", serde_json::to_string_pretty(&reply)?);
        }
        other => bail!("unknown agents subcommand `{other}`\n\n{USAGE}"),
    }
    Ok(())
}
