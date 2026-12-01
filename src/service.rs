//! `codeany service install|uninstall|status`: run `codeany serve` at boot
//! or login, for a machine CodeAny serves without anyone at it: a systemd
//! user service on Linux (lingering, so it runs with no one logged in), a
//! LaunchAgent on macOS.
//!
//! Where the app runs, it is the engine itself and needs none of this: it
//! keeps running without a window, and a `codeany serve` steps aside for it.

use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};

const USAGE: &str = "usage: codeany service install|uninstall|status";

pub fn run(args: &[String]) -> i32 {
    let result = match args.get(1).map(String::as_str) {
        Some("install") => install(),
        Some("uninstall") => uninstall(),
        Some("status") => status(),
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

/// This binary, as the service starts it.
fn executable() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("find this program")?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

/// Whether an engine answers here now (the service's, or the app's).
fn running() -> bool {
    crate::device_cli::call(None, "workspaces.list", serde_json::json!({})).is_ok()
}

fn status() -> Result<()> {
    let installed = unit_path().is_some_and(|p| p.exists());
    println!("service: {}", if installed { "installed" } else { "not installed" });
    println!("CodeAny here: {}", if running() { "running" } else { "not running" });
    if let Some(path) = unit_path().filter(|p| p.exists()) {
        println!("unit: {}", path.display());
    }
    Ok(())
}

// ---- Linux: systemd --user --------------------------------------------------

#[cfg(target_os = "linux")]
fn unit_path() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| crate::paths::user_home().join(".config"));
    Some(config.join("systemd/user/codeany.service"))
}

#[cfg(target_os = "linux")]
fn systemctl(args: &[&str]) -> Result<()> {
    let output = crate::command("systemctl").arg("--user").args(args).output().context("run systemctl")?;
    if !output.status.success() {
        bail!("systemctl --user {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn install() -> Result<()> {
    let exe = executable()?;
    let path = unit_path().expect("a unit path on Linux");
    let home = crate::paths::home();
    let mut env = String::new();
    // A data folder set for this shell stays the service's.
    if std::env::var_os("CODEANY_HOME").is_some() {
        env.push_str(&format!("Environment=\"CODEANY_HOME={}\"\n", home.display()));
    }
    let unit = format!(
        "[Unit]\nDescription=CodeAny\nAfter=network-online.target\nWants=network-online.target\n\n\
         [Service]\nExecStart=\"{}\" serve\n{env}Restart=on-failure\nRestartSec=5\n\n\
         [Install]\nWantedBy=default.target\n",
        exe.display()
    );
    std::fs::create_dir_all(path.parent().expect("a folder"))?;
    std::fs::write(&path, unit)?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", "codeany.service"])?;
    // Keep running with no one logged in (a server).
    let user = std::env::var("USER").unwrap_or_default();
    let linger = crate::command("loginctl").args(["enable-linger", &user]).output();
    if !linger.is_ok_and(|o| o.status.success()) {
        eprintln!("codeany: could not enable lingering; CodeAny runs while {user} is logged in (`sudo loginctl enable-linger {user}` keeps it running)");
    }
    println!("CodeAny runs as a service now (`systemctl --user status codeany`, logs: `journalctl --user -u codeany`)");
    Ok(())
}

#[cfg(target_os = "linux")]
fn uninstall() -> Result<()> {
    let path = unit_path().expect("a unit path on Linux");
    let _ = systemctl(&["disable", "--now", "codeany.service"]);
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    let _ = systemctl(&["daemon-reload"]);
    println!("The CodeAny service is removed");
    Ok(())
}

// ---- macOS: a LaunchAgent ----------------------------------------------------

#[cfg(target_os = "macos")]
const LABEL: &str = "ai.codeany.serve";

#[cfg(target_os = "macos")]
fn unit_path() -> Option<PathBuf> {
    Some(crate::paths::user_home().join(format!("Library/LaunchAgents/{LABEL}.plist")))
}

#[cfg(target_os = "macos")]
fn domain() -> String {
    // SAFETY: getuid cannot fail.
    format!("gui/{}", unsafe { libc::getuid() })
}

#[cfg(target_os = "macos")]
fn install() -> Result<()> {
    let exe = executable()?;
    let path = unit_path().expect("a plist path on macOS");
    let escape = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let log = crate::paths::home().join("serve.log");
    let mut env = String::new();
    if std::env::var_os("CODEANY_HOME").is_some() {
        env = format!(
            "<key>EnvironmentVariables</key><dict><key>CODEANY_HOME</key><string>{}</string></dict>\n",
            escape(&crate::paths::home().to_string_lossy())
        );
    }
    // Started again if it fails, not when it stops for the app (`yield`).
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>ProgramArguments</key><array><string>{}</string><string>serve</string></array>
{env}<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>StandardOutPath</key><string>{log}</string>
<key>StandardErrorPath</key><string>{log}</string>
</dict></plist>
"#,
        escape(&exe.to_string_lossy()),
        log = escape(&log.to_string_lossy()),
    );
    std::fs::create_dir_all(path.parent().expect("a folder"))?;
    let _ = crate::command("launchctl").args(["bootout", &format!("{}/{LABEL}", domain())]).output();
    std::fs::write(&path, plist)?;
    let output = crate::command("launchctl").args(["bootstrap", &domain()]).arg(&path).output()?;
    if !output.status.success() {
        bail!("launchctl bootstrap: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    println!("CodeAny runs at login now (log: {})", log.display());
    Ok(())
}

#[cfg(target_os = "macos")]
fn uninstall() -> Result<()> {
    let path = unit_path().expect("a plist path on macOS");
    let _ = crate::command("launchctl").args(["bootout", &format!("{}/{LABEL}", domain())]).output();
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    println!("The CodeAny service is removed");
    Ok(())
}

// ---- Elsewhere ---------------------------------------------------------------

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn unit_path() -> Option<PathBuf> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn install() -> Result<()> {
    bail!("not on this system yet: start `codeany serve` with the Task Scheduler")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn uninstall() -> Result<()> {
    bail!("not on this system yet")
}
