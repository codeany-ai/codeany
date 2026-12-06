//! `codeany service install|uninstall|status|stop`: run `codeany serve` at boot
//! or login, for a machine CodeAny serves without anyone at it: a systemd
//! user service on Linux (lingering, so it runs with no one logged in), a
//! LaunchAgent on macOS.
//!
//! The desktop and CLI both connect to the same background service.

use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};

const USAGE: &str = "usage: codeany service install|uninstall|status|stop";

pub fn run(args: &[String]) -> i32 {
    let result = match args.get(1).map(String::as_str) {
        Some("install") => install().map(|_| {
            let _ = std::fs::remove_file(opt_out());
            crate::sync_builtin_skills();
            crate::cli_install::sync_global_integrations();
        }),
        Some("uninstall") => uninstall().and_then(|_| {
            std::fs::create_dir_all(crate::paths::home())?;
            Ok(std::fs::write(opt_out(), b"")?)
        }),
        Some("status") => status(),
        Some("stop") => crate::device_cli::stop_from_cli(),
        // Used by SSH bootstrap to distinguish a live matching owner from
        // a stale file after a crash or PID reuse.
        Some("probe") => probe(),
        // Windows locks an executable while its service is running.
        #[cfg(windows)]
        Some("prepare-update") => match windows_stop_owner(args.get(2).map(PathBuf::from)) {
            Ok(true) => return 10,
            Ok(false) => return 0,
            Err(error) => Err(error),
        },
        #[cfg(windows)]
        Some("apply-update") => windows_apply_update(&args[2..]),
        #[cfg(windows)]
        Some("remove-owned") => scheduler("remove-owned", false).map(|_| ()),

        // Keep the original spelling for SSH bootstrap from older desktops.
        Some("enroll" | "enroll-ssh") => enroll(),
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

fn opt_out() -> PathBuf {
    crate::paths::home().join("service-disabled")
}

/// Installed desktop builds register the service on first launch. Custom
/// homes and development builds start a private process on demand.
#[cfg(target_os = "macos")]
pub fn is_read_only_or_translocated(path: &std::path::Path) -> bool {
    let translocated = path
        .components()
        .any(|component| component.as_os_str() == "AppTranslocation");
    if translocated {
        return true;
    }
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(cpath.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    (stat.f_flags & libc::MNT_RDONLY as u32) != 0
}

pub fn start_for_desktop() -> Result<bool> {
    if cfg!(debug_assertions) || std::env::var_os("CODEANY_HOME").is_some() || opt_out().exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(crate::paths::home())?;
    #[cfg(target_os = "macos")]
    {
        let exe = executable()?;
        if !exe
            .ancestors()
            .any(|p| p.extension().is_some_and(|s| s == "app"))
            || is_read_only_or_translocated(&exe)
        {
            return Ok(false);
        }
    }
    install()?;
    crate::sync_builtin_skills();
    crate::cli_install::sync_global_integrations();
    Ok(true)
}

/// This binary, as the service starts it.
fn executable() -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if let Some(path) = std::env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(path);
    }
    let exe = std::env::current_exe().context("find this program")?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

/// Whether an engine answers here now (the service's, or the app's).
fn running() -> bool {
    crate::device_cli::call(None, "workspaces.list", serde_json::json!({})).is_ok()
}

fn enroll() -> Result<()> {
    use std::io::Read as _;
    let params: serde_json::Value = serde_json::from_reader(std::io::stdin().lock().take(8192))?;
    // Existing running cores understand this method. Installing the new
    // command can enroll one without interrupting any of its agent tasks.
    let value = crate::device_cli::desktop_call("devices.enroll_ssh", params)?;
    println!(
        "{}",
        value
            .as_str()
            .context("CodeAny returned no enrollment result")?
    );
    Ok(())
}

fn probe() -> Result<()> {
    let info = crate::device_cli::desktop_call("hello", serde_json::Value::Null)?;
    let endpoints: serde_json::Value =
        serde_json::from_slice(&std::fs::read(crate::sync::core_file())?)?;
    if info["pid"].as_u64().is_none()
        || info["pid"] != endpoints["pid"]
        || endpoints["agent"]["port"].as_u64().is_none()
    {
        bail!("the background service is starting");
    }
    println!("{}", info["version"].as_str().context("missing version")?);
    Ok(())
}

fn status() -> Result<()> {
    #[cfg(windows)]
    let installed = scheduler("status", false)? == "installed";
    #[cfg(not(windows))]
    let installed = unit_path().is_some_and(|p| p.exists());
    println!(
        "service: {}",
        if installed {
            "installed"
        } else {
            "not installed"
        }
    );
    println!(
        "CodeAny here: {}",
        if running() { "running" } else { "not running" }
    );
    if let Some(path) = unit_path().filter(|p| p.exists()) {
        println!("unit: {}", path.display());
    }
    Ok(())
}

/// Multiple installs under one login can run with different data folders.
/// Keep the existing service name for the release profile.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn profile_suffix() -> String {
    use sha2::Digest as _;
    let home = crate::paths::home();
    if home == crate::paths::user_home().join(".codeany") {
        return String::new();
    }
    let root = std::path::absolute(&home).unwrap_or(home);
    let root = root.canonicalize().unwrap_or(root);
    let digest = sha2::Sha256::digest(root.as_os_str().as_encoded_bytes());
    format!("-{}", &format!("{digest:x}")[..16])
}

// ---- Linux: systemd --user --------------------------------------------------

#[cfg(target_os = "linux")]
fn unit_path() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| crate::paths::user_home().join(".config"));
    Some(config.join(format!("systemd/user/codeany{}.service", profile_suffix())))
}

#[cfg(target_os = "linux")]
fn systemctl(args: &[&str]) -> Result<()> {
    let output = crate::command("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .context("run systemctl")?;
    if !output.status.success() {
        bail!(
            "systemctl --user {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn install() -> Result<()> {
    let exe = executable()?;
    let path = unit_path().expect("a unit path on Linux");
    let home = crate::paths::home();
    let mut env = String::new();
    // Escape the service manager's unit syntax and specifier expansion.
    let quote = |path: &std::path::Path| -> Result<String> {
        let s = path.to_str().context("invalid service path")?;
        anyhow::ensure!(!s.contains(['\n', '\r']), "invalid service path");
        Ok(s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%"))
    };
    // A data folder set for this shell stays the service's.
    if std::env::var_os("CODEANY_HOME").is_some() {
        env.push_str(&format!("Environment=\"CODEANY_HOME={}\"\n", quote(&home)?));
    }
    let unit = format!(
        "[Unit]\nDescription=CodeAny\nAfter=network-online.target\nWants=network-online.target\n\n\
         [Service]\nExecStart=\"{}\" serve\n{env}LimitNOFILE=16384\nRestart=on-failure\nRestartSec=5\n\n\
         [Install]\nWantedBy=default.target\n",
        quote(&exe)?.replace('$', "$$")
    );
    std::fs::create_dir_all(path.parent().expect("a folder"))?;
    std::fs::write(&path, unit)?;
    systemctl(&["daemon-reload"])?;
    let name = path.file_name().unwrap().to_str().unwrap();
    if running() {
        systemctl(&["enable", name])?;
    } else if crate::serve::lock().is_ok() {
        // Use `restart` when engine.lock is free so a still-deactivating unit
        // is reliably started again instead of being treated as a no-op.
        systemctl(&["enable", name])?;
        systemctl(&["restart", name])?;
    } else {
        systemctl(&["enable", "--now", name])?;
    }
    // Keep running with no one logged in (a server).
    let user = std::env::var("USER").unwrap_or_default();
    let linger = crate::command("loginctl")
        .args(["enable-linger", &user])
        .output();
    if !linger.is_ok_and(|o| o.status.success()) {
        eprintln!(
            "codeany: could not enable lingering; CodeAny runs while {user} is logged in (`sudo loginctl enable-linger {user}` keeps it running)"
        );
    }
    println!(
        "CodeAny runs as a service now (`systemctl --user status codeany`, logs: `journalctl --user -u codeany`)"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn uninstall() -> Result<()> {
    let path = unit_path().expect("a unit path on Linux");
    let _ = systemctl(&[
        "disable",
        "--now",
        path.file_name().unwrap().to_str().unwrap(),
    ]);
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    let _ = systemctl(&["daemon-reload"]);
    println!("The CodeAny service is removed");
    Ok(())
}

// ---- macOS: a LaunchAgent ----------------------------------------------------

#[cfg(target_os = "macos")]
fn label() -> String {
    format!("ai.codeany.serve{}", profile_suffix())
}

#[cfg(target_os = "macos")]
fn unit_path() -> Option<PathBuf> {
    Some(crate::paths::user_home().join(format!("Library/LaunchAgents/{}.plist", label())))
}

#[cfg(target_os = "macos")]
fn domain() -> String {
    // SAFETY: getuid cannot fail.
    format!("gui/{}", unsafe { libc::getuid() })
}

#[cfg(target_os = "macos")]
fn parse_launchctl_pid(stdout: &str) -> Option<u32> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("pid = ") {
            if let Ok(pid) = rest.trim().parse::<u32>()
                && pid > 1
            {
                return Some(pid);
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
pub fn running_service_pid() -> Option<u32> {
    let job = format!("{}/{}", domain(), label());
    let output = crate::command("launchctl").args(["print", &job]).output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_launchctl_pid(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(not(target_os = "macos"))]
pub fn running_service_pid() -> Option<u32> {
    None
}

#[cfg(target_os = "macos")]
fn install() -> Result<()> {
    std::fs::create_dir_all(crate::paths::home())?;
    let exe = executable()?;
    let path = unit_path().expect("a plist path on macOS");
    let label = label();
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let log = crate::paths::home().join("serve.log");
    let mut env = String::new();
    if std::env::var_os("CODEANY_HOME").is_some() {
        env = format!(
            "<key>EnvironmentVariables</key><dict><key>CODEANY_HOME</key><string>{}</string></dict>\n",
            escape(&crate::paths::home().to_string_lossy())
        );
    }
    // launchd can attribute a desktop app's background job to its signed
    // bundle even though it is launched at login without a window.
    let association = exe
        .parent()
        .and_then(|p| p.parent())
        .filter(|p| p.file_name().is_some_and(|name| name == "Contents"))
        .and_then(|p| {
            crate::command("/usr/bin/plutil")
                .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
                .arg(p.join("Info.plist"))
                .output()
                .ok()
        })
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .filter(|id| matches!(id.trim(), "ai.codeany.desktop" | "ai.codeany.desktop.dev"))
        .map(|id| {
            format!(
                "<key>AssociatedBundleIdentifiers</key><array><string>{}</string></array>",
                id.trim()
            )
        })
        .unwrap_or_default();
    // A deliberate shutdown stays stopped until the next launch/login.
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
{association}
<key>ProgramArguments</key><array><string>{}</string><string>serve</string></array>
{env}<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>SoftResourceLimits</key><dict><key>NumberOfFiles</key><integer>16384</integer></dict>
<key>StandardOutPath</key><string>{log}</string>
<key>StandardErrorPath</key><string>{log}</string>
</dict></plist>
"#,
        escape(&exe.to_string_lossy()),
        log = escape(&log.to_string_lossy()),
    );
    std::fs::create_dir_all(path.parent().expect("a folder"))?;
    let job = format!("{}/{label}", domain());
    if std::fs::read_to_string(&path).is_ok_and(|s| s == plist)
        && crate::command("launchctl")
            .args(["print", &job])
            .output()?
            .status
            .success()
    {
        if !running() {
            // When no engine holds engine.lock, pass `-k` so launchd does not
            // silently no-op while an exiting process is still being reaped.
            let mut args = vec!["kickstart"];
            if crate::serve::lock().is_ok() {
                args.push("-k");
            }
            args.push(&job);
            let result = crate::command("launchctl").args(&args).output()?;
            anyhow::ensure!(
                result.status.success(),
                "launchctl kickstart: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        return Ok(());
    }
    let _ = crate::command("launchctl")
        .args(["bootout", &format!("{}/{label}", domain())])
        .output();
    std::fs::write(&path, plist)?;
    // `launchctl bootout` can complete asynchronously while the previous job is
    // tearing down; retry `bootstrap` briefly to avoid transient I/O errors.
    let mut last_err = String::new();
    let mut bootstrapped = false;
    for attempt in 0..4 {
        let output = crate::command("launchctl")
            .args(["bootstrap", &domain()])
            .arg(&path)
            .output()?;
        if output.status.success() {
            bootstrapped = true;
            break;
        }
        last_err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if attempt < 3 {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    if !bootstrapped {
        bail!("launchctl bootstrap: {last_err}");
    }
    println!("CodeAny runs at login now (log: {})", log.display());
    Ok(())
}

#[cfg(target_os = "macos")]
fn uninstall() -> Result<()> {
    let path = unit_path().expect("a plist path on macOS");
    let label = label();
    let _ = crate::command("launchctl")
        .args(["bootout", &format!("{}/{label}", domain())])
        .output();
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    println!("The CodeAny service is removed");
    Ok(())
}

// ---- Windows: per-user Task Scheduler entry -------------------------------

#[cfg(windows)]
fn unit_path() -> Option<PathBuf> {
    None
}

#[cfg(windows)]
fn windows_stop_owner(target: Option<PathBuf>) -> Result<bool> {
    let Ok(owner) = crate::device_cli::desktop_call("hello", serde_json::Value::Null) else {
        return Ok(false);
    };
    let Some(owner_path) = owner["executable"].as_str() else {
        return Ok(false);
    };
    let is_upgrade = target.is_some();
    let target = match target {
        Some(path) => path,
        None => executable()?,
    };
    if std::fs::canonicalize(owner_path)? != target.canonicalize()? {
        return Ok(false);
    }
    // During an in-place Windows upgrade, if a protocol-compatible background
    // service has active local work, move its running executable aside so the
    // installer can drop the new `codeany.exe` without interrupting tasks.
    if is_upgrade
        && owner["protocol"].as_u64() == Some(crate::desktop_core::PROTOCOL)
        && owner["local_idle"].as_bool() == Some(false)
    {
        let backup = target.with_extension("exe.old");
        let _ = std::fs::remove_file(&backup);
        if std::fs::rename(&target, &backup).is_ok() {
            if crate::device_cli::desktop_call(
                "defer_restart",
                serde_json::json!({ "executable": &target }),
            )
            .is_ok()
            {
                return Ok(false);
            }
            let _ = std::fs::rename(&backup, &target);
        }
    }
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    let pid = owner["pid"]
        .as_u64()
        .and_then(|p| u32::try_from(p).ok())
        .context("missing CodeAny PID")?;
    // Acquire a wait handle to this exact process before shutting it down.
    // Releasing the engine lock precedes Windows unmapping its executable.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    anyhow::ensure!(
        !handle.is_null(),
        "cannot wait for CodeAny to exit: {}",
        std::io::Error::last_os_error()
    );
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    crate::device_cli::stop_core()?;
    let status = unsafe { WaitForSingleObject(handle.as_raw_handle(), 20_000) };
    anyhow::ensure!(
        status == WAIT_OBJECT_0,
        "CodeAny is still using its installed executable"
    );
    Ok(true)
}

#[cfg(windows)]
fn windows_apply_update(args: &[String]) -> Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    let [pid, target, staged, forward @ ..] = args else {
        bail!("usage: codeany service apply-update <pid> <target> <staged> [args...]");
    };
    let pid: u32 = pid.parse().context("invalid PID")?;
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if !handle.is_null() {
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let status = unsafe { WaitForSingleObject(handle.as_raw_handle(), 30_000) };
        anyhow::ensure!(status == WAIT_OBJECT_0, "CodeAny did not exit in time for update");
    }
    let target_path = PathBuf::from(target);
    let staged_path = PathBuf::from(staged);
    let backup = target_path.with_extension("exe.old");
    let _ = std::fs::remove_file(&backup);
    std::fs::rename(&target_path, &backup).context("cannot move previous executable aside")?;
    if let Err(err) = std::fs::copy(&staged_path, &target_path) {
        let _ = std::fs::rename(&backup, &target_path);
        return Err(err).context("cannot install updated executable");
    }
    let _ = std::fs::remove_file(&backup);
    if !forward.is_empty() {
        crate::command(&target_path)
            .args(forward)
            .spawn()
            .context("cannot restart updated CodeAny")?;
    }
    Ok(())
}

#[cfg(windows)]
fn scheduler(action: &str, start: bool) -> Result<String> {
    use base64::Engine as _;
    let script: Vec<u8> = include_str!("../../../packaging/windows/service.ps1")
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(script);
    let mut command = crate::command("powershell.exe");
    let output = command
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
        .env("CODEANY_TASK_ACTION", action)
        .env("CODEANY_TASK_START", if start { "1" } else { "0" })
        .env("CODEANY_TASK_EXE", std::env::current_exe()?)
        .env(
            "CODEANY_TASK_HOME",
            std::path::absolute(crate::paths::home())?,
        )
        .output()
        .context("run Windows Task Scheduler")?;
    anyhow::ensure!(
        output.status.success(),
        "Windows Task Scheduler: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(windows)]
fn install() -> Result<()> {
    std::fs::create_dir_all(crate::paths::home())?;
    scheduler("install", !running())?;
    println!("CodeAny runs at login for this Windows user.");
    Ok(())
}

#[cfg(windows)]
fn uninstall() -> Result<()> {
    scheduler("remove", false)?;
    if !windows_stop_owner(None)? && running() {
        crate::device_cli::stop_core()?;
    }
    Ok(())
}

// ---- Elsewhere ---------------------------------------------------------------

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn unit_path() -> Option<PathBuf> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn install() -> Result<()> {
    bail!("not on this system yet: start `codeany serve` with the Task Scheduler")
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn uninstall() -> Result<()> {
    bail!("not on this system yet")
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::parse_launchctl_pid;

    #[test]
    fn parses_launchctl_pid_line() {
        let sample = "\tstate = running\n\tpid = 77062\n\tforks = 20485\n";
        assert_eq!(parse_launchctl_pid(sample), Some(77062));
        assert_eq!(parse_launchctl_pid("\tstate = not running\n"), None);
        assert_eq!(parse_launchctl_pid("\tpid = 1\n"), None);
    }
}
