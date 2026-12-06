//! Updates on Windows and Linux, where there is no Sparkle.
//!
//! The release workflow publishes `releases/desktop/latest.json` on the CDN:
//! each platform's newest version and its packages, with their SHA-256. The
//! app reads it at start and every few hours; when a newer version is out,
//! Settings → About and the sidebar offer it. Installing downloads the
//! package, checks its digest, and then:
//!
//! - Windows: runs the Inno Setup installer silently over this install (per
//!   user or for all users, as installed), which starts CodeAny again;
//! - Linux, from the `.deb` (`/usr/...`): installs it with `pkexec dpkg -i`;
//! - Linux, from the tarball: replaces this executable in place.
//!
//! Debug builds never look.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use futures::{StreamExt, channel::mpsc};
use gpui_kit::{App, AsyncApp, Global};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const FEED: &str = "https://cdn.codeany.ai/releases/desktop/latest.json";
/// Packages are only taken from here.
const CDN: &str = "https://cdn.codeany.ai/";
const CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);

/// The newer version that can be installed, if any.
#[derive(PartialEq, Eq)]
pub struct AvailableUpdate(pub Option<String>);

impl Global for AvailableUpdate {}

/// What the updater is doing, for Settings → About.
#[derive(Clone, PartialEq, Eq)]
pub enum Activity {
    Idle,
    Checking,
    UpToDate,
    Downloading,
    Installing,
    Failed(String),
}

pub struct UpdateActivity(pub Activity);

impl Global for UpdateActivity {}

enum Request {
    /// The periodic check: quiet, whatever it finds.
    Background,
    /// The person asked: install what was found, else look now.
    User,
}

static REQUESTS: OnceLock<mpsc::UnboundedSender<Request>> = OnceLock::new();

#[derive(Deserialize)]
struct Feed {
    windows: Option<Platform>,
    linux: Option<Platform>,
}

#[derive(Deserialize)]
struct Platform {
    version: String,
    #[serde(default)]
    files: Vec<Package>,
}

#[derive(Deserialize, Clone)]
struct Package {
    /// `setup` (Windows), `deb` or `tar` (Linux).
    kind: String,
    url: String,
    sha256: String,
}

pub fn start(cx: &mut App) -> bool {
    if cfg!(debug_assertions) || std::env::var_os("CODEANY_NO_UPDATES").is_some() {
        return false;
    }
    let (sender, mut requests) = mpsc::unbounded();
    if REQUESTS.set(sender.clone()).is_err() {
        return true;
    }
    cx.set_global(AvailableUpdate(None));
    cx.set_global(UpdateActivity(Activity::Idle));
    cx.spawn(async move |cx| {
        let mut found: Option<(String, Package)> = None;
        while let Some(request) = requests.next().await {
            let user = matches!(request, Request::User);
            if user {
                if let Some((_, package)) = found.clone() {
                    install(package, cx).await;
                    continue;
                }
                set_activity(cx, Activity::Checking);
            }
            match crate::agl_bridge::spawn(latest()).await {
                Ok(latest) => {
                    let version = latest.as_ref().map(|(version, _)| version.clone());
                    found = latest;
                    cx.update(|cx| {
                        if cx.global::<AvailableUpdate>().0 != version {
                            cx.set_global(AvailableUpdate(version.clone()));
                        }
                    });
                    if user {
                        set_activity(cx, if version.is_some() { Activity::Idle } else { Activity::UpToDate });
                    }
                }
                Err(err) if user => set_activity(cx, Activity::Failed(format!("{err:#}"))),
                Err(err) => eprintln!("codeany: checking for updates failed: {err:#}"),
            }
        }
    })
    .detach();
    cx.spawn(async move |cx| {
        loop {
            if sender.unbounded_send(Request::Background).is_err() {
                break;
            }
            cx.background_executor().timer(CHECK_INTERVAL).await;
        }
    })
    .detach();
    true
}

/// Install the update found, or look for one now.
pub fn check(_cx: &mut App) {
    if let Some(requests) = REQUESTS.get() {
        let _ = requests.unbounded_send(Request::User);
    }
}

fn set_activity(cx: &mut AsyncApp, activity: Activity) {
    cx.update(|cx| cx.set_global(UpdateActivity(activity)));
}

async fn install(package: Package, cx: &mut AsyncApp) {
    set_activity(cx, Activity::Downloading);
    let file = match crate::agl_bridge::spawn(download(package.clone())).await {
        Ok(file) => file,
        Err(err) => return set_activity(cx, Activity::Failed(format!("{err:#}"))),
    };
    set_activity(cx, Activity::Installing);
    let kind = package.kind;
    let installed = crate::agl_bridge::spawn(async move {
        tokio::task::spawn_blocking(move || apply(&file, &kind)).await?
    })
    .await;
    match installed {
        // The installer, or the relaunch, starts the new version.
        Ok(()) => cx.update(|cx| {
            crate::device_cli::stop_desktop_listener();
            cx.quit();
        }),
        Err(err) => set_activity(cx, Activity::Failed(format!("{err:#}"))),
    }
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("CodeAny/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()?)
}

/// The newer version this install can take, with its package.
async fn latest() -> Result<Option<(String, Package)>> {
    let feed: Feed = client()?
        .get(FEED)
        .header("Cache-Control", "no-cache")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .context("cannot reach cdn.codeany.ai")?
        .error_for_status()?
        .json()
        .await?;
    let platform = if cfg!(windows) { feed.windows } else { feed.linux };
    let Some(platform) = platform else { return Ok(None) };
    if !newer(&platform.version, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let kind = package_kind();
    // A version published without a package this install can use is not
    // offered: there would be nothing to install.
    Ok(platform
        .files
        .into_iter()
        .find(|file| file.kind == kind && file.url.starts_with(CDN))
        .map(|file| (platform.version, file)))
}

/// Which package updates this install.
fn package_kind() -> &'static str {
    if cfg!(windows) {
        return "setup";
    }
    let from_deb = std::env::current_exe().is_ok_and(|exe| exe.starts_with("/usr"));
    if from_deb { "deb" } else { "tar" }
}

/// Whether version `a` is newer than `b` (dotted numbers).
fn newer(a: &str, b: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> {
        v.trim().trim_start_matches('v').split(['.', '-', '+']).map_while(|part| part.parse().ok()).collect()
    };
    let (a, b) = (parse(a), parse(b));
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

async fn download(package: Package) -> Result<PathBuf> {
    let bytes = client()?
        .get(&package.url)
        .timeout(Duration::from_secs(15 * 60))
        .send()
        .await
        .context("cannot download the update")?
        .error_for_status()?
        .bytes()
        .await
        .context("the download was interrupted")?;
    let digest = format!("{:x}", Sha256::digest(&bytes));
    if !digest.eq_ignore_ascii_case(package.sha256.trim()) {
        bail!("the downloaded update is damaged (checksum mismatch)");
    }
    let name = package
        .url
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
        .ok_or_else(|| anyhow!("unexpected package name"))?
        .to_string();
    let dir = std::env::temp_dir().join("codeany-update");
    tokio::fs::create_dir_all(&dir).await?;
    let file = dir.join(name);
    tokio::fs::write(&file, &bytes).await?;
    Ok(file)
}

/// Install the downloaded package; afterwards the app quits.
#[cfg(windows)]
fn apply(file: &Path, _kind: &str) -> Result<()> {
    let exe = std::env::current_exe()?;
    // Update the install that runs: a per-user one under %LOCALAPPDATA%,
    // else the one for all users (Setup asks to elevate).
    let lower = |p: &Path| p.to_string_lossy().to_lowercase();
    let per_user = std::env::var_os("LOCALAPPDATA").is_some_and(|local| lower(&exe).starts_with(&lower(Path::new(&local))));
    let scope = if per_user { "/CURRENTUSER" } else { "/ALLUSERS" };
    std::process::Command::new(file)
        .args(["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS", scope, "/RELAUNCH=1"])
        .spawn()
        .context("cannot start the installer")?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn apply(file: &Path, kind: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    let exe = std::env::current_exe()?;
    if kind == "deb" {
        let status = Command::new("pkexec")
            .arg("dpkg")
            .arg("-i")
            .arg(file)
            .status()
            .map_err(|_| anyhow!("pkexec is missing: install {} yourself", file.display()))?;
        if !status.success() {
            bail!("the package was not installed: {}", file.display());
        }
    } else {
        let dir = file.with_extension("d");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let status = Command::new("tar").arg("-xzf").arg(file).arg("-C").arg(&dir).status()?;
        if !status.success() {
            bail!("cannot unpack the update");
        }
        let new = std::fs::read_dir(&dir)?
            .filter_map(|entry| entry.ok().map(|entry| entry.path().join("codeany")))
            .find(|path| path.is_file())
            .ok_or_else(|| anyhow!("the update has no codeany executable"))?;
        // Copied beside this one, then renamed over it: the running
        // executable stays intact until the swap.
        let staged = exe.with_file_name(".codeany.update");
        std::fs::copy(&new, &staged).with_context(|| format!("cannot write to {}", exe.parent().unwrap_or(&exe).display()))?;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&staged, &exe)?;
        let _ = std::fs::remove_dir_all(&dir);
    }
    // Start the new version once this one has exited (it holds the agent
    // service's port until then).
    Command::new("sh")
        .args(["-c", "while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; exec \"$2\"", "sh"])
        .arg(std::process::id().to_string())
        .arg(&exe)
        .spawn()
        .context("cannot start the new version")?;
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn apply(_file: &Path, _kind: &str) -> Result<()> {
    bail!("updates are not supported on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(newer("0.1.18", "0.1.17"));
        assert!(newer("0.2.0", "0.1.99"));
        assert!(newer("v1.0", "0.9.9"));
        assert!(!newer("0.1.17", "0.1.17"));
        assert!(!newer("0.1.9", "0.1.17"));
        assert!(!newer("", "0.1.17"));
    }

    #[test]
    fn reads_the_feed() {
        let feed: Feed = serde_json::from_str(
            r#"{"windows":{"version":"0.1.18","files":[{"kind":"setup","url":"https://cdn.codeany.ai/releases/0.1.18/CodeAny_0.1.18_x64_setup.exe","sha256":"ab"}]},"linux":{"version":"0.1.18"}}"#,
        )
        .unwrap();
        assert_eq!(feed.windows.unwrap().files[0].kind, "setup");
        assert!(feed.linux.unwrap().files.is_empty());
    }
}
