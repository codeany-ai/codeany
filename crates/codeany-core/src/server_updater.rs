//! Self-update for headless CodeAny servers (`codeany serve` and `codeany update`).
//!
//! Server releases are published to `{cdn}/releases/server/latest.txt`:
//! ```text
//! version 0.1.25
//! linux-x86_64 https://cdn.codeany.ai/releases/0.1.25/codeany-server_0.1.25_linux_x86_64.tar.gz <sha256>
//! ```
//!
//! When running as a headless release build (`!cfg!(feature = "app")`),
//! `codeany serve` checks this index periodically and whenever a paired/account
//! device asks it to update (`core.update`). After verifying the SHA-256 digest
//! and the unpacked binary's `--version`, it waits until no agent turns or
//! scheduled tasks are active, atomically replaces the executable, and restarts
//! cleanly in place.

use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use futures::{StreamExt as _, channel::mpsc};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

const INITIAL_DELAY: Duration = Duration::from_secs(2 * 60);
const CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
const IDLE_POLL: Duration = Duration::from_secs(10);
const LATEST_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerRelease {
    pub version: String,
    pub url: String,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateOutcome {
    /// `"up_to_date"`, `"restarting"`, or `"scheduled"`.
    pub status: String,
    pub version: String,
}

enum Trigger {
    Background,
    Remote(tokio::sync::oneshot::Sender<Result<UpdateOutcome>>),
}

static TRIGGERS: OnceLock<mpsc::UnboundedSender<Trigger>> = OnceLock::new();
static RESTART: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);
static RESTART_FLAG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(windows)]
static WINDOWS_STAGED: LazyLock<Mutex<Option<PathBuf>>> = LazyLock::new(Default::default);
static LATEST_CACHE: LazyLock<Mutex<Option<(Instant, Option<String>)>>> = LazyLock::new(Default::default);

/// Whether this binary is a standalone headless server build that can replace
/// itself from `releases/server/latest.txt`.
pub fn can_self_update() -> bool {
    crate::is_server_mode() && current_target().is_some()
}

/// Whether periodic background self-updates should run in `codeany serve`.
pub fn auto_update_enabled() -> bool {
    can_self_update() && !cfg!(debug_assertions) && std::env::var_os("CODEANY_NO_UPDATES").is_none()
}

/// The target key used in `releases/server/latest.txt`.
pub fn current_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux-x86_64"),
        ("linux", "aarch64") => Some("linux-aarch64"),
        ("macos", "aarch64") => Some("macos-aarch64"),
        ("macos", "x86_64") => Some("macos-x86_64"),
        ("windows", "x86_64") => Some("windows-x86_64"),
        _ => None,
    }
}

/// Compare two version strings: true when `candidate` is strictly newer than `current`.
pub fn newer(candidate: &str, current: &str) -> bool {
    let parse_semver = |v: &str| semver::Version::parse(v.trim().trim_start_matches('v')).ok();
    if let (Some(a), Some(b)) = (parse_semver(candidate), parse_semver(current)) {
        return a > b;
    }
    let parse_nums = |v: &str| -> Vec<u64> {
        v.trim()
            .trim_start_matches('v')
            .split(['.', '-', '+'])
            .map_while(|part| part.parse().ok())
            .collect()
    };
    let (a, b) = (parse_nums(candidate), parse_nums(current));
    if a.is_empty() {
        return false;
    }
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

/// Parse `releases/server/latest.txt` and extract the release for `target`.
pub fn parse_server_index(index: &str, target: &str, allowed_cdn: &str) -> Result<Option<ServerRelease>> {
    let mut version: Option<String> = None;
    let mut matched: Option<(String, String)> = None;
    for raw in index.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        match parts.as_slice() {
            ["version", v] => version = Some((*v).to_string()),
            [t, url, sha] if *t == target => matched = Some(((*url).to_string(), (*sha).to_string())),
            _ => {}
        }
    }
    let Some(version) = version else { return Ok(None) };
    let Some((url, sha256)) = matched else { return Ok(None) };
    let prefix = format!("{}/", allowed_cdn.trim_end_matches('/'));
    if !url.starts_with(&prefix) {
        bail!("refusing update package outside CDN ({url})");
    }
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid update checksum in release index");
    }
    Ok(Some(ServerRelease { version, url, sha256 }))
}

/// Parse only the `version` line from `releases/server/latest.txt`.
pub fn parse_latest_version(index: &str) -> Option<String> {
    index.lines().find_map(|raw| {
        let mut parts = raw.split_whitespace();
        (parts.next() == Some("version")).then(|| parts.next().map(str::to_string)).flatten()
    })
}

fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("CodeAny/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()?)
}

async fn fetch_index() -> Result<(String, String)> {
    let cdn = crate::paths::server_cdn();
    let cdn = cdn.trim_end_matches('/').to_string();
    let url = format!("{cdn}/releases/server/latest.txt");
    let body = http_client()?
        .get(&url)
        .header("Cache-Control", "no-cache")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .with_context(|| format!("cannot reach {cdn}"))?
        .error_for_status()?
        .text()
        .await?;
    Ok((cdn, body))
}

/// Latest server version published on the CDN, cached briefly for Settings → Devices.
pub async fn cached_latest_version() -> Option<String> {
    {
        let cache = LATEST_CACHE.lock().unwrap();
        if let Some((at, version)) = cache.as_ref()
            && at.elapsed() < LATEST_CACHE_TTL
        {
            return version.clone();
        }
    }
    let version = fetch_index().await.ok().and_then(|(_, body)| parse_latest_version(&body));
    *LATEST_CACHE.lock().unwrap() = Some((Instant::now(), version.clone()));
    version
}

/// Check the CDN for a newer server release matching this machine's OS/arch.
pub async fn fetch_latest() -> Result<Option<ServerRelease>> {
    let target = current_target().ok_or_else(|| anyhow!("updates are not supported on this platform"))?;
    let (cdn, body) = fetch_index().await?;
    let Some(release) = parse_server_index(&body, target, &cdn)? else {
        return Ok(None);
    };
    if !newer(&release.version, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    Ok(Some(release))
}

/// Download `release`, verify its SHA-256 digest, unpack the binary, and check
/// that `<bin> --version` matches `release.version`.
pub async fn download_and_verify(release: &ServerRelease) -> Result<(PathBuf, PathBuf)> {
    let bytes = http_client()?
        .get(&release.url)
        .timeout(Duration::from_secs(15 * 60))
        .send()
        .await
        .context("cannot download the update")?
        .error_for_status()?
        .bytes()
        .await
        .context("the download was interrupted")?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    if !digest.eq_ignore_ascii_case(release.sha256.trim()) {
        bail!("the downloaded update is damaged (checksum mismatch)");
    }
    let version = release.version.clone();
    tokio::task::spawn_blocking(move || unpack_and_verify(&bytes, &version)).await?
}

fn unpack_and_verify(bytes: &[u8], expected_version: &str) -> Result<(PathBuf, PathBuf)> {
    let dir = std::env::temp_dir().join(format!("codeany-update-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir)?;
    let result = (|| -> Result<PathBuf> {
        let archive = dir.join("codeany.tar.gz");
        std::fs::write(&archive, bytes)?;
        let bin_name = if cfg!(windows) { "codeany.exe" } else { "codeany" };
        let tar = if cfg!(windows) { "tar.exe" } else { "tar" };
        let status = crate::command(tar)
            .args(["-xzf"])
            .arg(&archive)
            .arg("-C")
            .arg(&dir)
            .arg(bin_name)
            .status()
            .with_context(|| format!("cannot run {tar}"))?;
        if !status.success() {
            bail!("cannot unpack the update archive");
        }
        let bin = dir.join(bin_name);
        anyhow::ensure!(bin.is_file(), "the update archive contains no {bin_name}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
        }
        let out = crate::command(&bin)
            .arg("--version")
            .output()
            .context("cannot verify the downloaded binary")?;
        if !out.status.success() {
            bail!("the downloaded binary failed to run");
        }
        let reported = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let expected = format!("codeany {expected_version}");
        if reported != expected {
            bail!("unexpected binary version: got '{reported}', expected '{expected}'");
        }
        Ok(bin)
    })();
    match result {
        Ok(bin) => Ok((dir, bin)),
        Err(err) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(err)
        }
    }
}

/// Atomically replace the running executable on Unix, or stage it beside the
/// executable on Windows for `service apply-update`.
fn stage_replacement(verified_bin: &Path) -> Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot locate current executable")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let parent = exe.parent().ok_or_else(|| anyhow!("executable has no parent folder"))?;
    let staged = parent.join(format!(
        ".codeany.update-{}{}",
        uuid::Uuid::new_v4().simple(),
        if cfg!(windows) { ".exe" } else { "" }
    ));
    std::fs::copy(verified_bin, &staged)
        .with_context(|| format!("cannot write to {}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        if let Err(err) = std::fs::rename(&staged, &exe) {
            let _ = std::fs::remove_file(&staged);
            return Err(err).with_context(|| format!("cannot replace {}", exe.display()));
        }
        Ok(exe)
    }
    #[cfg(windows)]
    {
        Ok(staged)
    }
}

/// Signal `codeany serve` to shut down cleanly and restart into the updated binary.
fn request_restart() {
    RESTART_FLAG.store(true, std::sync::atomic::Ordering::SeqCst);
    RESTART.notify_waiters();
}

/// Future resolved when the updater asks `codeany serve` to restart.
pub async fn restart_requested() {
    if RESTART_FLAG.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    RESTART.notified().await;
}

/// Whether `codeany serve` is exiting to restart into an updated binary.
pub fn is_restarting() -> bool {
    RESTART_FLAG.load(std::sync::atomic::Ordering::SeqCst)
}

/// Replace the current Unix process image with the newly installed executable.
/// Called by `codeany serve` only after all state, DB, and locks have been released.
#[cfg(unix)]
pub fn exec_self() -> ! {
    use std::os::unix::process::CommandExt as _;
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok().or(Some(p)))
        .unwrap_or_else(|| PathBuf::from("codeany"));
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let err = std::process::Command::new(&exe).args(&args).exec();
    eprintln!("codeany: failed to restart into {}: {err}", exe.display());
    // Non-zero exit lets systemd / launchd restart the service cleanly.
    std::process::exit(75);
}

/// Spawn the staged executable on Windows to swap `codeany.exe` once this process exits.
#[cfg(windows)]
pub fn finish_windows_restart() {
    let Some(staged) = WINDOWS_STAGED.lock().unwrap().take() else { return };
    let Ok(exe) = std::env::current_exe() else { return };
    let exe = exe.canonicalize().unwrap_or(exe);
    let mut cmd = crate::command(&staged);
    cmd.args(["service", "apply-update", &std::process::id().to_string()])
        .arg(&exe)
        .arg(&staged);
    for arg in std::env::args_os().skip(1) {
        cmd.arg(arg);
    }
    if let Err(err) = cmd.spawn() {
        eprintln!("codeany: failed to launch Windows update helper: {err}");
        let _ = std::fs::remove_file(&staged);
    }
}

/// Start the background auto-update loop inside `codeany serve`.
/// `is_idle` is checked on the local task set before restarting.
pub fn start_background(is_idle: impl Fn() -> bool + 'static) {
    let (tx, mut rx) = mpsc::unbounded::<Trigger>();
    if TRIGGERS.set(tx.clone()).is_err() {
        return;
    }

    // Periodic timer only when automatic background updates are enabled.
    if auto_update_enabled() {
        tokio::task::spawn_local(async move {
            tokio::time::sleep(INITIAL_DELAY).await;
            loop {
                if tx.unbounded_send(Trigger::Background).is_err() {
                    break;
                }
                tokio::time::sleep(CHECK_INTERVAL).await;
            }
        });
    }

    let is_idle = std::rc::Rc::new(is_idle);
    tokio::task::spawn_local(async move {
        let mut pending_version: Option<String> = None;
        while let Some(trigger) = rx.next().await {
            match trigger {
                Trigger::Background => {
                    if pending_version.is_some() || !auto_update_enabled() {
                        continue;
                    }
                    let release = match crate::agl_bridge::spawn(fetch_latest()).await {
                        Ok(Some(release)) => release,
                        Ok(None) => continue,
                        Err(err) => {
                            eprintln!("codeany: auto-update check failed: {err:#}");
                            continue;
                        }
                    };
                    eprintln!("codeany: downloading server update {}…", release.version);
                    let (dir, bin) = match crate::agl_bridge::spawn({
                        let release = release.clone();
                        async move { download_and_verify(&release).await }
                    })
                    .await
                    {
                        Ok(pair) => pair,
                        Err(err) => {
                            eprintln!("codeany: auto-update download failed: {err:#}");
                            continue;
                        }
                    };
                    if let Err(err) = apply_verified(&dir, &bin) {
                        eprintln!("codeany: auto-update install failed: {err:#}");
                        continue;
                    }
                    let version = release.version.clone();
                    pending_version = Some(version.clone());
                    eprintln!("codeany: installed {version}, waiting for idle to restart…");
                    let idle_check = is_idle.clone();
                    tokio::task::spawn_local(async move {
                        while !idle_check() {
                            tokio::time::sleep(IDLE_POLL).await;
                        }
                        eprintln!("codeany: restarting into {version}…");
                        request_restart();
                    });
                }
                Trigger::Remote(reply) => {
                    if let Some(version) = &pending_version {
                        let _ = reply.send(Ok(UpdateOutcome {
                            status: "scheduled".into(),
                            version: version.clone(),
                        }));
                        continue;
                    }
                    if !can_self_update() {
                        let _ = reply.send(Err(anyhow!(
                            "This device runs the desktop app; update it in Settings → About."
                        )));
                        continue;
                    }
                    let release = match crate::agl_bridge::spawn(fetch_latest()).await {
                        Ok(Some(release)) => release,
                        Ok(None) => {
                            let _ = reply.send(Ok(UpdateOutcome {
                                status: "up_to_date".into(),
                                version: env!("CARGO_PKG_VERSION").into(),
                            }));
                            continue;
                        }
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            continue;
                        }
                    };
                    let (dir, bin) = match crate::agl_bridge::spawn({
                        let release = release.clone();
                        async move { download_and_verify(&release).await }
                    })
                    .await
                    {
                        Ok(pair) => pair,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            continue;
                        }
                    };
                    if let Err(err) = apply_verified(&dir, &bin) {
                        let _ = reply.send(Err(err));
                        continue;
                    }
                    let version = release.version.clone();
                    pending_version = Some(version.clone());
                    let idle = is_idle();
                    let status = if idle { "restarting" } else { "scheduled" };
                    let _ = reply.send(Ok(UpdateOutcome { status: status.into(), version: version.clone() }));
                    let idle_check = is_idle.clone();
                    tokio::task::spawn_local(async move {
                        if idle {
                            // Give the WebSocket RPC response a moment to flush before restarting.
                            tokio::time::sleep(Duration::from_millis(350)).await;
                        } else {
                            eprintln!("codeany: update {version} installed; will restart once idle.");
                            while !idle_check() {
                                tokio::time::sleep(IDLE_POLL).await;
                            }
                        }
                        eprintln!("codeany: restarting into {version}…");
                        request_restart();
                    });
                }
            }
        }
    });
}

fn apply_verified(temp_dir: &Path, verified_bin: &Path) -> Result<()> {
    let res = stage_replacement(verified_bin);
    let _ = std::fs::remove_dir_all(temp_dir);
    let staged = res?;
    #[cfg(windows)]
    {
        *WINDOWS_STAGED.lock().unwrap() = Some(staged);
    }
    #[cfg(not(windows))]
    let _ = staged;
    Ok(())
}

/// Trigger an update on this running `codeany serve` instance (called by `core.update` RPC
/// and local `devices.update` IPC).
pub async fn trigger_update() -> Result<UpdateOutcome> {
    if !can_self_update() {
        bail!("This device runs the desktop app; update it in Settings → About.");
    }
    let sender = TRIGGERS
        .get()
        .ok_or_else(|| anyhow!("server updater is not running on this instance"))?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    sender
        .unbounded_send(Trigger::Remote(tx))
        .map_err(|_| anyhow!("server updater stopped"))?;
    rx.await.map_err(|_| anyhow!("server updater cancelled"))?
}

/// `codeany update`: update this standalone server binary and restart `codeany serve` if running.
pub fn cli(args: &[String]) -> i32 {
    if args.get(1).is_some_and(|a| a == "-h" || a == "--help") {
        println!("usage: codeany update\n\nDownload and install the latest CodeAny server release.");
        return 0;
    }
    if !can_self_update() {
        eprintln!("codeany: desktop builds update from Settings → About in the CodeAny app.");
        return 1;
    }
    // If `codeany serve` is already running, let it download, swap, and restart smoothly.
    if crate::serve::lock().is_err() {
        match crate::device_cli::desktop_call("devices.update_self", serde_json::Value::Null)
            .and_then(|v| Ok(serde_json::from_value::<UpdateOutcome>(v)?))
        {
            Ok(outcome) => {
                match outcome.status.as_str() {
                    "up_to_date" => println!("CodeAny {} is already up to date.", outcome.version),
                    "restarting" => println!("Updated CodeAny to {}. Restarting service…", outcome.version),
                    _ => println!("Updated CodeAny to {}. Service will restart once idle.", outcome.version),
                }
                return 0;
            }
            Err(err) => {
                eprintln!("codeany: {err:#}");
                return 1;
            }
        }
    }
    // Offline: update the binary in place directly.
    let result = crate::agl_bridge::runtime().block_on(async {
        let Some(release) = fetch_latest().await? else {
            return Ok(None);
        };
        println!("Downloading CodeAny {}…", release.version);
        let (dir, bin) = download_and_verify(&release).await?;
        #[cfg(unix)]
        {
            apply_verified(&dir, &bin)?;
        }
        #[cfg(windows)]
        {
            let staged = stage_replacement(&bin)?;
            let _ = std::fs::remove_dir_all(&dir);
            let exe = std::env::current_exe().context("cannot locate current executable")?;
            let exe = exe.canonicalize().unwrap_or(exe);
            let mut cmd = crate::command(&staged);
            cmd.args(["service", "apply-update", &std::process::id().to_string()])
                .arg(&exe)
                .arg(&staged);
            cmd.spawn().context("cannot start update helper")?;
        }
        Ok::<Option<String>, anyhow::Error>(Some(release.version))
    });
    match result {
        Ok(Some(version)) => {
            println!("Updated CodeAny to {version}.");
            0
        }
        Ok(None) => {
            println!("CodeAny {} is already up to date.", env!("CARGO_PKG_VERSION"));
            0
        }
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_server_release_index_and_checks_cdn_and_sha() {
        let index = "\
version 0.1.26
linux-x86_64 https://cdn.codeany.ai/releases/0.1.26/codeany-server_0.1.26_linux_x86_64.tar.gz 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
macos-aarch64 https://cdn.codeany.ai/releases/0.1.26/codeany-server_0.1.26_macos_aarch64.tar.gz fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210
";
        let release = parse_server_index(index, "linux-x86_64", "https://cdn.codeany.ai")
            .unwrap()
            .unwrap();
        assert_eq!(release.version, "0.1.26");
        assert!(release.url.ends_with("linux_x86_64.tar.gz"));
        assert_eq!(parse_latest_version(index).as_deref(), Some("0.1.26"));
        assert!(parse_server_index(index, "windows-x86_64", "https://cdn.codeany.ai").unwrap().is_none());

        let evil = "\
version 0.1.26
linux-x86_64 https://evil.example/codeany.tar.gz 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
";
        assert!(parse_server_index(evil, "linux-x86_64", "https://cdn.codeany.ai").is_err());

        let bad_sha = "\
version 0.1.26
linux-x86_64 https://cdn.codeany.ai/releases/0.1.26/a.tar.gz not-a-sha
";
        assert!(parse_server_index(bad_sha, "linux-x86_64", "https://cdn.codeany.ai").is_err());
    }

    #[test]
    fn compares_semver_versions() {
        assert!(newer("0.1.26", "0.1.25"));
        assert!(newer("0.2.0", "0.1.99"));
        assert!(newer("0.1.26", "0.1.26-rc.1"));
        assert!(!newer("0.1.25", "0.1.25"));
        assert!(!newer("0.1.24", "0.1.25"));
    }
}
