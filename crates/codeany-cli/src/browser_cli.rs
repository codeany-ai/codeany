//! `codeany browser`: unified Browser Use CLI (user Chrome extension or headless
//! Chromium CDP fallback), working locally or on any connected `--device`.

use anyhow::{Result, anyhow, bail};
use codeany_core::device_cli::call;
use serde_json::{Value, json};

pub fn is_command(arg: &str) -> bool {
    arg == "browser"
}

pub const USAGE: &str = "usage:
  codeany browser status [--device <name>] [--json]
  codeany browser install-host [--extension-id <id>] [--device <name>] [--json]
  codeany browser allow-site <origin> | revoke-site <origin> [--device <name>] [--json]
  codeany browser enable | disable [--device <name>] [--json]
  codeany browser enable-headless | disable-headless [--device <name>] [--json]
  codeany browser tabs [--mode auto|user|headless] [--device <name>] [--json]
  codeany browser open <url> [--mode auto|user|headless] [--screenshot] [--device <name>] [--json]
  codeany browser navigate <url> [--tab <id>] [--mode ...] [--screenshot] [--device <name>] [--json]
  codeany browser snapshot [--tab <id>] [--mode ...] [--screenshot] [--device <name>] [--json]
  codeany browser read [--tab <id>] [--offset <n>] [--mode ...] [--device <name>] [--json]
  codeany browser click [--tab <id>] (--element <n> | --x <px> --y <px>) [--mode ...] [--device <name>] [--json]
  codeany browser type [--tab <id>] --text <text> [--element <n>] [--clear] [--submit] [--mode ...] [--device <name>] [--json]
  codeany browser key [--tab <id>] --key <key> [--mode ...] [--device <name>] [--json]
  codeany browser scroll [--tab <id>] [--direction up|down] [--amount <px>] [--mode ...] [--device <name>] [--json]
  codeany browser select [--tab <id>] --element <n> --value <val> [--mode ...] [--device <name>] [--json]
  codeany browser wait [--tab <id>] [--ms <n>] [--text <needle>] [--mode ...] [--device <name>] [--json]
  codeany browser screenshot [--tab <id>] [--mode ...] [--device <name>] [--json]
  codeany browser eval [--tab <id>] <js-expression> [--device <name>] [--json]
  codeany browser steps --steps '<json-array>' [--tab <id>] [--mode ...] [--device <name>] [--json]
  codeany browser close [--tab <id>] [--mode ...] [--device <name>] [--json]
  codeany browser stop [--session <id>] [--device <name>] [--json]";

pub fn run(args: &[String]) -> i32 {
    match cli(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

pub fn status(device: Option<&str>) -> Result<Value> {
    call(device, "browser.status", json!({}))
}

pub fn install_host(device: Option<&str>, extension_ids: Vec<String>) -> Result<Value> {
    call(device, "browser.install_host", json!({ "extension_ids": extension_ids }))
}

pub fn call_action(
    device: Option<&str>,
    action: &str,
    args: Value,
    mode: Option<&str>,
    session: Option<&str>,
    include_images: bool,
) -> Result<Value> {
    call(
        device,
        "browser.call",
        json!({
            "action": action,
            "args": args,
            "mode": mode.unwrap_or("auto"),
            "session": session.unwrap_or("default"),
            "include_images": include_images,
        }),
    )
}

pub fn stop(device: Option<&str>, session: Option<&str>) -> Result<Value> {
    call(device, "browser.stop", json!({ "session": session.unwrap_or("default") }))
}

pub fn config(device: Option<&str>, patch: Value) -> Result<Value> {
    call(device, "automation.config", patch)
}

fn cli(args: &[String]) -> Result<()> {
    let sub = args.get(1).map(String::as_str).unwrap_or("status");
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{USAGE}");
        return Ok(());
    }
    let rest = if args.len() > 2 { &args[2..] } else { &[] };
    let mut device: Option<String> = None;
    let mut mode: Option<String> = None;
    let mut session: Option<String> = std::env::var("CODEANY_THREAD").ok().map(|t| format!("thread:{t}"));
    let mut want_json = false;
    let mut tab_id: Option<u64> = None;
    let mut element: Option<u64> = None;
    let mut x: Option<f64> = None;
    let mut y: Option<f64> = None;
    let mut text: Option<String> = None;
    let mut key: Option<String> = None;
    let mut value: Option<String> = None;
    let mut direction: Option<String> = None;
    let mut amount: Option<f64> = None;
    let mut dx: Option<f64> = None;
    let mut dy: Option<f64> = None;
    let mut offset: Option<u64> = None;
    let mut ms: Option<u64> = None;
    let mut steps: Option<Value> = None;
    let mut screenshot = false;
    let mut clear = false;
    let mut submit = false;
    let mut extension_ids: Vec<String> = Vec::new();
    let mut pos = Vec::new();

    let parse_ref = |raw: &str| -> Result<u64> {
        raw.trim()
            .trim_matches(|c| c == '[' || c == ']')
            .parse()
            .map_err(|_| anyhow!("--element expects an integer"))
    };

    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let mut val = |flag: &str| it.next().cloned().ok_or_else(|| anyhow!("{flag} needs a value"));
        match arg.as_str() {
            "--device" | "-d" => device = Some(val("--device")?),
            "--mode" => mode = Some(val("--mode")?),
            "--session" => session = Some(val("--session")?),
            "--json" => want_json = true,
            "--tab" | "--tab-id" => tab_id = Some(val("--tab")?.parse().map_err(|_| anyhow!("--tab expects an integer"))?),
            "--element" | "--ref" | "--target" => element = Some(parse_ref(&val(arg)?)?),
            "--x" => x = Some(val("--x")?.parse().map_err(|_| anyhow!("--x expects a number"))?),
            "--y" => y = Some(val("--y")?.parse().map_err(|_| anyhow!("--y expects a number"))?),
            "--text" => text = Some(val("--text")?),
            "--key" => key = Some(val("--key")?),
            "--value" => value = Some(val("--value")?),
            "--direction" => direction = Some(val("--direction")?),
            "--amount" => amount = Some(val("--amount")?.parse().map_err(|_| anyhow!("--amount expects a number"))?),
            "--dx" => dx = Some(val("--dx")?.parse().map_err(|_| anyhow!("--dx expects a number"))?),
            "--dy" => dy = Some(val("--dy")?.parse().map_err(|_| anyhow!("--dy expects a number"))?),
            "--offset" => offset = Some(val("--offset")?.parse().map_err(|_| anyhow!("--offset expects an integer"))?),
            "--ms" => ms = Some(val("--ms")?.parse().map_err(|_| anyhow!("--ms expects an integer"))?),
            "--steps" => steps = Some(serde_json::from_str(&val("--steps")?)?),
            "--screenshot" => screenshot = true,
            "--clear" => clear = true,
            "--submit" => submit = true,
            "--extension-id" => extension_ids.push(val("--extension-id")?),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other if !other.starts_with('-') || other.parse::<f64>().is_ok() => pos.push(other.to_string()),
            other => bail!("unknown option {other}"),
        }
    }

    let dev = device.as_deref();
    let sess = session.as_deref();
    let reply = match sub {
        "status" => status(dev)?,
        "install-host" => install_host(dev, extension_ids)?,
        "enable" => config(dev, json!({ "browser_use_enabled": true }))?,
        "disable" => config(dev, json!({ "browser_use_enabled": false }))?,
        "enable-headless" => config(dev, json!({ "headless_browser_enabled": true }))?,
        "disable-headless" => config(dev, json!({ "headless_browser_enabled": false }))?,
        "allow-site" => {
            let origin = pos.first().ok_or_else(|| anyhow!("site origin is required"))?;
            config(dev, json!({ "allow_site": origin }))?
        }
        "revoke-site" => {
            let origin = pos.first().ok_or_else(|| anyhow!("site origin is required"))?;
            config(dev, json!({ "revoke_site": origin }))?
        }
        "stop" => stop(dev, sess)?,
        other => {
            let mut a = serde_json::Map::new();
            if let Some(id) = tab_id {
                a.insert("tab_id".into(), json!(id));
            }
            if let Some(el) = element {
                a.insert("element".into(), json!(el));
            }
            if let Some(v) = x {
                a.insert("x".into(), json!(v));
            }
            if let Some(v) = y {
                a.insert("y".into(), json!(v));
            }
            if let Some(v) = text {
                a.insert("text".into(), json!(v));
            }
            if let Some(v) = key {
                a.insert("key".into(), json!(v));
            }
            if let Some(v) = value {
                a.insert("value".into(), json!(v));
            }
            if let Some(v) = direction {
                a.insert("direction".into(), json!(v));
            }
            if let Some(v) = amount {
                a.insert("amount".into(), json!(v));
            }
            if let Some(v) = dx {
                a.insert("dx".into(), json!(v));
            }
            if let Some(v) = dy {
                a.insert("dy".into(), json!(v));
                if !a.contains_key("direction") {
                    a.insert("direction".into(), json!(if v < 0.0 { "up" } else { "down" }));
                }
                if !a.contains_key("amount") {
                    a.insert("amount".into(), json!(v.abs()));
                }
            }
            if let Some(v) = offset {
                a.insert("offset".into(), json!(v));
            }
            if let Some(v) = ms {
                a.insert("ms".into(), json!(v));
            }
            if let Some(v) = steps {
                a.insert("steps".into(), v);
            }
            if screenshot {
                a.insert("screenshot".into(), json!(true));
            }
            if clear {
                a.insert("clear".into(), json!(true));
            }
            if submit {
                a.insert("submit".into(), json!(true));
            }
            match other {
                "open" | "navigate" | "goto" => {
                    let url = pos.first().ok_or_else(|| anyhow!("url is required"))?;
                    a.insert("url".into(), json!(url));
                }
                "click" if !a.contains_key("element") && !a.contains_key("x") => {
                    if let Some(first) = pos.first()
                        && let Ok(n) = parse_ref(first)
                    {
                        a.insert("element".into(), json!(n));
                    }
                }
                "type" if !a.contains_key("text") => {
                    if let Some(first) = pos.first() {
                        a.insert("text".into(), json!(first));
                    }
                }
                "key" if !a.contains_key("key") => {
                    if let Some(first) = pos.first() {
                        a.insert("key".into(), json!(first));
                    }
                }
                "scroll" if !a.contains_key("dy") && !a.contains_key("amount") => {
                    if let Some(first) = pos.first()
                        && let Ok(v) = first.parse::<f64>()
                    {
                        a.insert("dy".into(), json!(v));
                        a.insert("direction".into(), json!(if v < 0.0 { "up" } else { "down" }));
                        a.insert("amount".into(), json!(v.abs()));
                    }
                }
                "snapshot" | "read" | "screenshot" | "shot" | "close" if !a.contains_key("tab_id") => {
                    if let Some(first) = pos.first()
                        && let Ok(id) = first.parse::<u64>()
                    {
                        a.insert("tab_id".into(), json!(id));
                    }
                }
                "wait" if !a.contains_key("ms") && !a.contains_key("text") => {
                    if let Some(first) = pos.first() {
                        if let Ok(n) = first.parse::<u64>() {
                            a.insert("ms".into(), json!(n));
                        } else {
                            a.insert("text".into(), json!(first));
                        }
                    }
                }
                "steps" if !a.contains_key("steps") => {
                    if let Some(first) = pos.first() {
                        a.insert("steps".into(), serde_json::from_str(first)?);
                    }
                }
                "eval" => {
                    let expr = pos.join(" ");
                    if expr.trim().is_empty() {
                        bail!("JavaScript expression is required");
                    }
                    a.insert("expression".into(), json!(expr));
                }
                _ => {}
            }
            call_action(dev, other, Value::Object(a), mode.as_deref(), sess, false)?
        }
    };

    if want_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else if let Some(tree) = reply["tree"].as_str() {
        let tid = reply["tab_id"].as_u64().unwrap_or(0);
        let title = reply["title"].as_str().unwrap_or("");
        let url = reply["url"].as_str().unwrap_or("");
        let m = reply["mode"].as_str().unwrap_or("");
        println!("# [{tid}] {title}\nurl: {url}  mode: {m}");
        if let Some(done) = reply["done"].as_str() {
            println!("done: {done}");
        }
        if let Some(shot) = reply["screenshot_path"].as_str() {
            println!("screenshot: {shot}");
        }
        println!("\n{tree}");
    } else {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    }
    Ok(())
}
