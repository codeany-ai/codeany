//! `codeany computer`: macOS Computer Use CLI backed by `codeany-core::computer_use`
//! and `agl`'s built-in `__computer` helper.

use anyhow::{Result, anyhow, bail};
use codeany_core::device_cli::call;
use serde_json::{Value, json};

pub fn is_command(arg: &str) -> bool {
    arg == "computer"
}

pub const USAGE: &str = "usage:
  codeany computer permissions [--request] [--device <name>] [--json]
  codeany computer enable | disable [--device <name>] [--json]
  codeany computer allow-app <bundle_id> | revoke-app <bundle_id> [--device <name>] [--json]
  codeany computer apps [--device <name>] [--json]
  codeany computer state --app <app> [--window <id>] [--device <name>] [--json]
  codeany computer open --app <app> [--device <name>] [--json]
  codeany computer click --app <app> (--element <n> | --x <px> --y <px>) [--state <id>] [--foreground] [--device <name>] [--json]
  codeany computer type --app <app> --text <text> [--element <n>] [--state <id>] [--submit] [--foreground] [--device <name>] [--json]
  codeany computer key --app <app> --key <combo> [--state <id>] [--foreground] [--device <name>] [--json]
  codeany computer scroll --app <app> [--direction up|down|left|right] [--amount <n>] [--x <px> --y <px>] [--state <id>] [--device <name>] [--json]
  codeany computer drag --app <app> --from-x <x1> --from-y <y1> --to-x <x2> --to-y <y2> [--state <id>] [--device <name>] [--json]
  codeany computer set-value --app <app> --element <n> --value <val> [--state <id>] [--device <name>] [--json]
  codeany computer action --app <app> --element <n> --action <ax_action> [--state <id>] [--device <name>] [--json]
  codeany computer steps --app <app> --steps '<json-array>' [--state <id>] [--device <name>] [--json]
  codeany computer stop | reset [--session <id>] [--device <name>] [--json]";

pub fn run(args: &[String]) -> i32 {
    match cli(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

pub fn permissions(device: Option<&str>, request: bool) -> Result<Value> {
    call(device, "computer.permissions", json!({ "request": request }))
}

pub fn call_action(
    device: Option<&str>,
    action: &str,
    args: Value,
    session: Option<&str>,
    include_images: bool,
) -> Result<Value> {
    call(
        device,
        "computer.call",
        json!({
            "action": action,
            "args": args,
            "session": session.unwrap_or("default"),
            "include_images": include_images,
        }),
    )
}

pub fn stop(device: Option<&str>, session: Option<&str>) -> Result<Value> {
    call(device, "computer.stop", json!({ "session": session.unwrap_or("default") }))
}

pub fn reset(device: Option<&str>, session: Option<&str>) -> Result<Value> {
    call(device, "computer.reset", json!({ "session": session.unwrap_or("default") }))
}

pub fn config(device: Option<&str>, patch: Value) -> Result<Value> {
    call(device, "automation.config", patch)
}

fn cli(args: &[String]) -> Result<()> {
    let sub = args.get(1).map(String::as_str).unwrap_or("permissions");
    if matches!(sub, "-h" | "--help" | "help") {
        println!("{USAGE}");
        return Ok(());
    }
    let rest = if args.len() > 2 { &args[2..] } else { &[] };
    let mut device: Option<String> = None;
    let mut session: Option<String> = std::env::var("CODEANY_THREAD").ok().map(|t| format!("thread:{t}"));
    let mut want_json = false;
    let mut request = false;
    let mut app: Option<String> = None;
    let mut window: Option<Value> = None;
    let mut element: Option<u64> = None;
    let mut x: Option<f64> = None;
    let mut y: Option<f64> = None;
    let mut from_x: Option<f64> = None;
    let mut from_y: Option<f64> = None;
    let mut to_x: Option<f64> = None;
    let mut to_y: Option<f64> = None;
    let mut text: Option<String> = None;
    let mut key: Option<String> = None;
    let mut value: Option<String> = None;
    let mut ax_action: Option<String> = None;
    let mut state_id: Option<String> = None;
    let mut direction: Option<String> = None;
    let mut amount: Option<f64> = None;
    let mut dx: Option<f64> = None;
    let mut dy: Option<f64> = None;
    let mut steps: Option<Value> = None;
    let mut foreground: Option<bool> = None;
    let mut submit = false;
    let mut double_click = false;
    let mut right_click = false;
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
            "--session" => session = Some(val("--session")?),
            "--json" => want_json = true,
            "--request" => request = true,
            "--app" => app = Some(val("--app")?),
            "--window" => {
                let raw = val("--window")?;
                window = Some(raw.parse::<u64>().map(|n| json!(n)).unwrap_or_else(|_| json!(raw)));
            }
            "--element" | "--ref" | "--target" => element = Some(parse_ref(&val(arg)?)?),
            "--x" => x = Some(val("--x")?.parse().map_err(|_| anyhow!("--x expects a number"))?),
            "--y" => y = Some(val("--y")?.parse().map_err(|_| anyhow!("--y expects a number"))?),
            "--from-x" => from_x = Some(val("--from-x")?.parse().map_err(|_| anyhow!("--from-x expects a number"))?),
            "--from-y" => from_y = Some(val("--from-y")?.parse().map_err(|_| anyhow!("--from-y expects a number"))?),
            "--to-x" => to_x = Some(val("--to-x")?.parse().map_err(|_| anyhow!("--to-x expects a number"))?),
            "--to-y" => to_y = Some(val("--to-y")?.parse().map_err(|_| anyhow!("--to-y expects a number"))?),
            "--text" => text = Some(val("--text")?),
            "--key" => key = Some(val("--key")?),
            "--value" => value = Some(val("--value")?),
            "--action" => ax_action = Some(val("--action")?),
            "--state" => state_id = Some(val("--state")?),
            "--direction" => direction = Some(val("--direction")?),
            "--amount" => amount = Some(val("--amount")?.parse().map_err(|_| anyhow!("--amount expects a number"))?),
            "--dx" => dx = Some(val("--dx")?.parse().map_err(|_| anyhow!("--dx expects a number"))?),
            "--dy" => dy = Some(val("--dy")?.parse().map_err(|_| anyhow!("--dy expects a number"))?),
            "--steps" => steps = Some(serde_json::from_str(&val("--steps")?)?),
            "--foreground" => foreground = Some(true),
            "--no-foreground" => foreground = Some(false),
            "--submit" => submit = true,
            "--double" => double_click = true,
            "--right" => right_click = true,
            "--screenshot" => {}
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
        "permissions" | "status" => permissions(dev, request)?,
        "enable" => config(dev, json!({ "computer_use_enabled": true }))?,
        "disable" => config(dev, json!({ "computer_use_enabled": false }))?,
        "allow-app" => {
            let bundle = app.or_else(|| pos.first().cloned()).ok_or_else(|| anyhow!("bundle_id is required"))?;
            config(dev, json!({ "allow_app": bundle }))?
        }
        "revoke-app" => {
            let bundle = app.or_else(|| pos.first().cloned()).ok_or_else(|| anyhow!("bundle_id is required"))?;
            config(dev, json!({ "revoke_app": bundle }))?
        }
        "stop" => stop(dev, sess)?,
        "reset" => reset(dev, sess)?,
        "apps" | "list-apps" => call_action(dev, "apps", json!({}), sess, false)?,
        other => {
            let mut a = serde_json::Map::new();
            let app_from_flag = app.is_some();
            let mut pos_idx = 0usize;
            if let Some(app_name) = app {
                a.insert("app".into(), json!(app_name));
            } else if let Some(first) = pos.first() {
                a.insert("app".into(), json!(first));
                pos_idx = 1;
            }
            if let Some(w) = window {
                a.insert("window".into(), w);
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
            if let Some(v) = from_x {
                a.insert("from_x".into(), json!(v));
            }
            if let Some(v) = from_y {
                a.insert("from_y".into(), json!(v));
            }
            if let Some(v) = to_x {
                a.insert("to_x".into(), json!(v));
            }
            if let Some(v) = to_y {
                a.insert("to_y".into(), json!(v));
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
            if let Some(v) = ax_action {
                a.insert("action".into(), json!(v));
            }
            if let Some(v) = state_id {
                a.insert("state_id".into(), json!(v));
            }
            if let Some(v) = direction {
                a.insert("direction".into(), json!(v));
            }
            if let Some(v) = amount {
                a.insert("amount".into(), json!(v));
            }
            if let Some(v) = dx {
                if !a.contains_key("direction") && v != 0.0 {
                    a.insert("direction".into(), json!(if v < 0.0 { "left" } else { "right" }));
                    a.insert("amount".into(), json!(v.abs()));
                }
            }
            if let Some(v) = dy {
                if !a.contains_key("direction") {
                    a.insert("direction".into(), json!(if v < 0.0 { "up" } else { "down" }));
                }
                if !a.contains_key("amount") {
                    a.insert("amount".into(), json!(v.abs()));
                }
            }
            if let Some(v) = steps {
                a.insert("steps".into(), v);
            }
            if let Some(fg) = foreground {
                a.insert("foreground".into(), json!(fg));
            }
            if submit {
                a.insert("submit".into(), json!(true));
            }
            if double_click {
                a.insert("clicks".into(), json!(2));
            }
            if right_click {
                a.insert("button".into(), json!("right"));
            }
            if app_from_flag || pos.len() > pos_idx {
                let extra = pos.get(pos_idx);
                match other {
                    "type" if !a.contains_key("text") => {
                        if let Some(v) = extra {
                            a.insert("text".into(), json!(v));
                        }
                    }
                    "key" if !a.contains_key("key") => {
                        if let Some(v) = extra {
                            a.insert("key".into(), json!(v));
                        }
                    }
                    "click" if !a.contains_key("element") && !a.contains_key("x") => {
                        if let Some(v) = extra
                            && let Ok(n) = parse_ref(v)
                        {
                            a.insert("element".into(), json!(n));
                        }
                    }
                    "steps" if !a.contains_key("steps") => {
                        if let Some(v) = extra {
                            a.insert("steps".into(), serde_json::from_str(v)?);
                        }
                    }
                    _ => {}
                }
            }
            call_action(dev, other, Value::Object(a), sess, false)?
        }
    };

    if want_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else if let Some(tree) = reply["tree"].as_str() {
        let app_name = reply["app"]["name"].as_str().unwrap_or("");
        let state = reply["state_id"].as_str().unwrap_or("");
        println!("# {app_name} (state_id: {state})");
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
