//! `codeany ssh` and `codeany device` administration commands backed by
//! `codeany-core::desktop_devices` and `codeany-core::ssh`.

use anyhow::{Result, anyhow, bail};
use codeany_core::{device_cli::desktop_call, ssh};
use serde_json::{Value, json};

pub fn is_command(arg: &str) -> bool {
    matches!(arg, "ssh" | "device")
}

pub const USAGE: &str = "usage:
  codeany ssh list [--json]
  codeany ssh add --name <name> --host <host> [--user <user>] [--port <port>] [--identity <key>] [--password <pw>] [--json]
  codeany ssh test --host <host> [--user <user>] [--port <port>] [--identity <key>] [--password <pw>] [--json]
  codeany ssh remove <id> [--json]
  codeany ssh share <id> [--json]
  codeany device state [--json]
  codeany device list [--json]
  codeany device rename <id> <name> [--json]
  codeany device revoke <id> [--json]
  codeany device unpair <public_key> [--json]
  codeany device measure [--json]";

pub fn run(args: &[String]) -> i32 {
    match cli(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

pub fn ssh_list() -> Result<Value> {
    let servers = ssh::servers();
    let state = desktop_call("devices.state", json!({})).ok();
    let conns = state
        .as_ref()
        .and_then(|s| s["ssh_connections"].as_object())
        .cloned()
        .unwrap_or_default();
    let items: Vec<Value> = servers
        .into_iter()
        .map(|s| {
            let conn = conns.get(&s.id).cloned().unwrap_or(Value::Null);
            json!({
                "id": s.id,
                "machine": s.machine(),
                "name": s.name,
                "host": s.host,
                "user": s.user,
                "port": s.port,
                "auth": s.auth,
                "identity_file": s.identity_file,
                "core": s.core,
                "connection": conn,
            })
        })
        .collect();
    Ok(json!({ "servers": items }))
}

pub fn ssh_save(mut server: ssh::Server) -> Result<Value> {
    if server.id.trim().is_empty() {
        server.id = uuid::Uuid::new_v4().simple().to_string();
    }
    let id = server.id.clone();
    desktop_call("devices.ssh_save", serde_json::to_value(server)?)?;
    Ok(json!({ "ok": true, "id": id }))
}

pub fn ssh_test(server: ssh::Server) -> Result<Value> {
    desktop_call("devices.ssh_test", serde_json::to_value(server)?)
}

pub fn ssh_remove(id: &str) -> Result<Value> {
    desktop_call("devices.ssh_remove", json!({ "id": id }))?;
    Ok(json!({ "ok": true, "id": id }))
}

pub fn ssh_share(id: &str) -> Result<Value> {
    desktop_call("devices.ssh_share", json!({ "id": id }))
}

pub fn device_admin(action: &str, params: Value) -> Result<Value> {
    match action {
        "state" => desktop_call("devices.state", json!({})),
        "list" => desktop_call("devices.list", json!({})),
        "rename" => desktop_call("devices.rename", params),
        "revoke" => desktop_call("devices.revoke", params),
        "unpair" => desktop_call("devices.unpair", params),
        "measure" => desktop_call("devices.measure", json!({})),
        "invite" => desktop_call("devices.invite", json!({})),
        "accept" => desktop_call("devices.accept", params),
        "decline" => desktop_call("devices.decline", params),
        "update_remote" => desktop_call("devices.update_remote", params),
        other => bail!("unknown device admin action `{other}`"),
    }
}

fn cli(args: &[String]) -> Result<()> {
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let sub = args.get(1).map(String::as_str).unwrap_or("list");
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{USAGE}");
        return Ok(());
    }
    let rest = if args.len() > 2 { &args[2..] } else { &[] };
    let mut want_json = false;
    let mut name: Option<String> = None;
    let mut host: Option<String> = None;
    let mut user: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut identity: Option<String> = None;
    let mut password: Option<String> = None;
    let mut id_flag: Option<String> = None;
    let mut pos = Vec::new();

    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let mut val = |flag: &str| it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match arg.as_str() {
            "--json" => want_json = true,
            "--id" => id_flag = Some(val("--id")?),
            "--name" => name = Some(val("--name")?),
            "--host" => host = Some(val("--host")?),
            "--user" => user = Some(val("--user")?),
            "--port" => port = Some(val("--port")?.parse()?),
            "--identity" | "-i" => identity = Some(val("--identity")?),
            "--password" => password = Some(val("--password")?),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            s if s.starts_with('-') => bail!("unknown flag `{s}`\n\n{USAGE}"),
            s => pos.push(s.to_string()),
        }
    }

    let reply = if cmd == "ssh" {
        match sub {
            "list" | "ls" => ssh_list()?,
            "add" | "save" => {
                let host = host.or_else(|| pos.first().cloned()).ok_or_else(|| anyhow!("--host is required"))?;
                let name = name.unwrap_or_else(|| host.clone());
                let auth = if identity.is_some() {
                    ssh::Auth::Identity
                } else if password.is_some() {
                    ssh::Auth::Password
                } else {
                    ssh::Auth::Default
                };
                let server = ssh::Server {
                    id: id_flag.unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()),
                    name,
                    host,
                    user,
                    port,
                    auth,
                    identity_file: identity,
                    password,
                    core: false,
                };
                ssh_save(server)?
            }
            "test" => {
                let host = host.or_else(|| pos.first().cloned()).ok_or_else(|| anyhow!("--host is required"))?;
                let auth = if identity.is_some() {
                    ssh::Auth::Identity
                } else if password.is_some() {
                    ssh::Auth::Password
                } else {
                    ssh::Auth::Default
                };
                let server = ssh::Server {
                    id: id_flag.unwrap_or_default(),
                    name: name.unwrap_or_else(|| host.clone()),
                    host,
                    user,
                    port,
                    auth,
                    identity_file: identity,
                    password,
                    core: false,
                };
                ssh_test(server)?
            }
            "remove" | "rm" | "delete" => {
                let id = pos.first().ok_or_else(|| anyhow!("server id is required"))?;
                ssh_remove(id)?
            }
            "share" => {
                let id = pos.first().ok_or_else(|| anyhow!("server id is required"))?;
                ssh_share(id)?
            }
            other => bail!("unknown ssh subcommand `{other}`\n\n{USAGE}"),
        }
    } else {
        match sub {
            "state" | "list" | "measure" | "invite" => device_admin(sub, json!({}))?,
            "rename" => {
                let id = pos.first().ok_or_else(|| anyhow!("device id is required"))?;
                let new_name = pos.get(1).ok_or_else(|| anyhow!("new name is required"))?;
                device_admin("rename", json!({ "id": id, "name": new_name }))?
            }
            "revoke" => {
                let id = pos.first().ok_or_else(|| anyhow!("device id is required"))?;
                device_admin("revoke", json!({ "id": id }))?
            }
            "unpair" => {
                let key = pos.first().ok_or_else(|| anyhow!("public key is required"))?;
                device_admin("unpair", json!({ "key": key }))?
            }
            other => bail!("unknown device subcommand `{other}`\n\n{USAGE}"),
        }
    };

    if want_json || cmd == "device" || sub != "list" {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        let servers = reply["servers"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if servers.is_empty() {
            println!("No SSH servers configured.");
        } else {
            for s in servers {
                let id = s["id"].as_str().unwrap_or("");
                let name = s["name"].as_str().unwrap_or("");
                let host = s["host"].as_str().unwrap_or("");
                let user = s["user"].as_str().unwrap_or("");
                let target = if user.is_empty() { host.to_string() } else { format!("{user}@{host}") };
                println!("{id}  {name}  ({target})");
            }
        }
    }
    Ok(())
}
