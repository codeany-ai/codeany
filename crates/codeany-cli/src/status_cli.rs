//! `codeany status` and `codeany doctor`: inspect CodeAny core health,
//! version, devices, built-in skills, and local capabilities.

use anyhow::Result;
use codeany_core::{agl_bridge, cli_install, device_cli::desktop_call, paths};
use serde_json::{Value, json};

pub fn is_command(arg: &str) -> bool {
    matches!(arg, "status" | "doctor")
}

pub fn run(args: &[String]) -> i32 {
    let want_json = args.iter().any(|a| a == "--json");
    let doctor = args.first().map(String::as_str) == Some("doctor");
    match collect(doctor) {
        Ok(report) => {
            if want_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
            } else {
                print_human(&report, doctor);
            }
            0
        }
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

pub fn collect(doctor: bool) -> Result<Value> {
    let hello = desktop_call("hello", Value::Null);
    let running = hello.is_ok();
    let device_state = if running {
        desktop_call("devices.state", json!({})).ok()
    } else {
        None
    };
    let skills_dir = paths::home().join("skills").join(codeany_skills::SKILL_NAME);
    let skills_synced = skills_dir.join("SKILL.md").is_file();
    let linked_skills = codeany_skills::linked_dirs(
        &skills_dir,
        &paths::user_home(),
        &agl_bridge::user_skill_home_overrides(),
    );
    let cli_status = cli_install::status();

    let mut report = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "home": paths::home(),
        "service_running": running,
        "service": hello.as_ref().ok().cloned().unwrap_or(Value::Null),
        "cli": cli_status,
        "skills": {
            "dir": skills_dir,
            "synced": skills_synced,
            "linked": linked_skills,
            "auto_disabled": cli_install::is_skills_auto_disabled(),
            "topics": codeany_skills::topics(),
        },
        "devices_state": device_state.unwrap_or(Value::Null),
    });

    if doctor && running {
        if let Ok(agents) = codeany_core::device_cli::call(None, "agents.list", json!({})) {
            let ready: Vec<&str> = agents
                .as_array()
                .into_iter()
                .flatten()
                .filter(|a| a["available"].as_bool().unwrap_or(false))
                .filter_map(|a| a["id"].as_str())
                .collect();
            report["ready_agents"] = json!(ready);
        }
        report["computer_use_supported"] = json!(agl::computer::supported());
        if let Ok(browser) = codeany_core::device_cli::call(None, "browser.status", json!({})) {
            report["browser"] = browser;
        }
        if let Ok(computer) = codeany_core::device_cli::call(None, "computer.permissions", json!({ "request": false })) {
            report["computer"] = computer;
        }
    }
    Ok(report)
}

fn print_human(report: &Value, doctor: bool) {
    println!("CodeAny {}", report["version"].as_str().unwrap_or(""));
    println!("  home:    {}", report["home"].as_str().unwrap_or(""));
    let running = report["service_running"].as_bool().unwrap_or(false);
    if running {
        let pid = report["service"]["pid"].as_u64().unwrap_or(0);
        println!("  service: running (pid {pid})");
    } else {
        println!("  service: stopped (run `codeany serve` or open CodeAny)");
    }
    let cli_in_path = report["cli"]["in_path"].as_bool().unwrap_or(false);
    let cli_links = report["cli"]["installed"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);
    println!(
        "  cli:     {} ({} link{})",
        if cli_in_path { "on PATH" } else { "not on PATH (run `codeany cli install`)" },
        cli_links,
        if cli_links == 1 { "" } else { "s" }
    );
    let linked_count = report["skills"]["linked"]
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);
    println!(
        "  skills:  {} ({}, {} agent dir{} linked)",
        if report["skills"]["synced"].as_bool().unwrap_or(false) {
            "synced"
        } else {
            "not synced yet (run `codeany skills sync`)"
        },
        report["skills"]["dir"].as_str().unwrap_or(""),
        linked_count,
        if linked_count == 1 { "" } else { "s" }
    );
    if doctor {
        if let Some(agents) = report["ready_agents"].as_array() {
            let list: Vec<&str> = agents.iter().filter_map(Value::as_str).collect();
            println!("  agents:  {}", if list.is_empty() { "none".into() } else { list.join(", ") });
        }
        println!(
            "  computer_use: {} (enabled: {}, accessibility: {}, screen_recording: {})",
            if report["computer_use_supported"].as_bool().unwrap_or(false) {
                "supported"
            } else {
                "unsupported"
            },
            report["computer"]["enabled"].as_bool().unwrap_or(false),
            report["computer"]["accessibility"].as_bool().unwrap_or(false),
            report["computer"]["screen_recording"].as_bool().unwrap_or(false),
        );
        if report.get("browser").is_some() {
            println!(
                "  browser_use:  mode={} (extension_connected: {}, headless_available: {})",
                report["browser"]["default_mode"].as_str().unwrap_or("unknown"),
                report["browser"]["extension_connected"].as_bool().unwrap_or(false),
                report["browser"]["headless_available"].as_bool().unwrap_or(false),
            );
        }
    }
}
