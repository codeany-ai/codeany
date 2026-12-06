//! Automatic global registration of the `codeany` CLI binary and built-in
//! agent skills during installation, updates, and service startup.
//!
//! - On macOS / Linux, symlinks the active release executable into `~/.local/bin/codeany`
//!   (and writable Homebrew / `/usr/local/bin` directories on macOS) without ever
//!   requiring sudo or clobbering unrelated binaries.
//! - On Windows, idempotently adds the installed executable's directory to the
//!   user's `PATH`.
//! - Links `~/.codeany/skills/codeany` into `~/.agents/skills/codeany` and every
//!   detected agent's skills directory so external TUIs (Antigravity, Claude Code,
//!   Codex, Gemini CLI, Cursor, OpenCode, Kiro) discover CodeAny automatically.
//!
//! Automatic registration only runs for installed release builds (never debug
//! builds, custom `CODEANY_HOME` instances, or macOS DMG / AppTranslocation
//! mounts) and respects explicit user opt-outs (`codeany cli uninstall` /
//! `codeany skills unlink`).

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::Serialize;

pub fn cli_opt_out_path() -> PathBuf {
    crate::paths::home().join("cli-install-disabled")
}

pub fn skills_opt_out_path() -> PathBuf {
    crate::paths::home().join("skills-link-disabled")
}

pub fn is_cli_auto_disabled() -> bool {
    cli_opt_out_path().exists()
}

pub fn is_skills_auto_disabled() -> bool {
    skills_opt_out_path().exists()
}

pub fn set_cli_auto_disabled(disabled: bool) -> Result<()> {
    let path = cli_opt_out_path();
    if disabled {
        std::fs::create_dir_all(crate::paths::home())?;
        std::fs::write(&path, b"")?;
    } else {
        let _ = std::fs::remove_file(&path);
    }
    Ok(())
}

pub fn set_skills_auto_disabled(disabled: bool) -> Result<()> {
    let path = skills_opt_out_path();
    if disabled {
        std::fs::create_dir_all(crate::paths::home())?;
        std::fs::write(&path, b"")?;
    } else {
        let _ = std::fs::remove_file(&path);
    }
    Ok(())
}

/// Resolved path of the current `codeany` executable.
pub fn resolved_executable() -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if let Some(path) = std::env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(path);
    }
    let exe = std::env::current_exe().context("locate current codeany executable")?;
    Ok(exe.canonicalize().unwrap_or(exe))
}

/// Whether this process is an installed release build eligible to register
/// global CLI links and standard agent skill links automatically.
pub fn can_auto_register() -> bool {
    if cfg!(debug_assertions) || std::env::var_os("CODEANY_HOME").is_some() {
        return false;
    }
    let Ok(exe) = resolved_executable() else {
        return false;
    };
    #[cfg(target_os = "macos")]
    {
        if crate::service::is_read_only_or_translocated(&exe) {
            return false;
        }
        // Desktop builds on macOS should only register globally once installed
        // inside a `.app` bundle (not from ad-hoc `target/release` runs).
        if !crate::is_server_mode()
            && !exe
                .ancestors()
                .any(|p| p.extension().is_some_and(|s| s == "app"))
        {
            return false;
        }
    }
    let _ = exe;
    true
}

#[derive(Debug, Clone, Serialize)]
pub struct CliStatus {
    pub executable: Option<PathBuf>,
    pub installed: Vec<PathBuf>,
    pub in_path: bool,
    pub auto_disabled: bool,
}

/// Automatically register the global `codeany` CLI binary and link built-in
/// skills into standard/detected agent directories when running as an installed
/// release build.
pub fn sync_global_integrations() {
    if !can_auto_register() {
        return;
    }
    if !is_cli_auto_disabled()
        && let Err(err) = register_current_exe()
    {
        eprintln!("codeany: register global cli: {err:#}");
    }
    sync_skills_links_auto();
}

/// Automatically link `~/.codeany/skills/codeany` into `~/.agents/skills/codeany`
/// and every detected local agent skills directory when enabled.
pub fn sync_skills_links_auto() {
    if !can_auto_register() || is_skills_auto_disabled() {
        return;
    }
    let user_home = crate::paths::user_home();
    if user_home.as_os_str().is_empty() {
        return;
    }
    let source = crate::paths::skills_dir().join(codeany_skills::SKILL_NAME);
    let overrides = crate::agl_bridge::user_skill_home_overrides();
    if let Err(err) = codeany_skills::link_to_with_overrides(
        &source,
        &user_home,
        codeany_skills::LinkTarget::Auto,
        &overrides,
    ) {
        eprintln!("codeany: link builtin skills: {err:#}");
    }
}

/// Explicitly register the current `codeany` binary on `PATH` and re-enable
/// automatic updates on future launches/upgrades.
pub fn install() -> Result<CliStatus> {
    set_cli_auto_disabled(false)?;
    register_current_exe()?;
    Ok(status())
}

/// Explicitly remove CodeAny-managed global CLI links / `PATH` entries and
/// prevent automatic re-registration on future startups.
pub fn uninstall() -> Result<Vec<PathBuf>> {
    set_cli_auto_disabled(true)?;
    unregister_current_exe()
}

/// Inspect current global CLI registration state.
pub fn status() -> CliStatus {
    let exe = resolved_executable().ok();
    let user_home = crate::paths::user_home();
    #[cfg(unix)]
    let (installed, in_path) = {
        let dirs = candidate_bin_dirs(&user_home);
        let installed = installed_cli_paths(&dirs, exe.as_deref());
        let in_path = installed
            .iter()
            .filter_map(|p| p.parent())
            .any(is_dir_in_path)
            || exe.as_deref().and_then(Path::parent).is_some_and(is_dir_in_path);
        (installed, in_path)
    };
    #[cfg(windows)]
    let (installed, in_path) = {
        let dir = exe.as_deref().and_then(Path::parent);
        let in_path = dir.is_some_and(is_dir_in_path_windows);
        let installed = if in_path {
            exe.clone().into_iter().collect()
        } else {
            Vec::new()
        };
        (installed, in_path)
    };
    #[cfg(not(any(unix, windows)))]
    let (installed, in_path) = (Vec::new(), false);
    let _ = user_home;
    CliStatus {
        executable: exe,
        installed,
        in_path,
        auto_disabled: is_cli_auto_disabled(),
    }
}

fn register_current_exe() -> Result<Vec<PathBuf>> {
    let exe = resolved_executable()?;
    #[cfg(unix)]
    {
        let user_home = crate::paths::user_home();
        if user_home.as_os_str().is_empty() {
            return Ok(Vec::new());
        }
        let dirs = candidate_bin_dirs(&user_home);
        install_cli_into_dirs(&exe, &dirs)
    }
    #[cfg(windows)]
    {
        register_exe_windows(&exe)?;
        Ok(vec![exe])
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = exe;
        Ok(Vec::new())
    }
}

fn unregister_current_exe() -> Result<Vec<PathBuf>> {
    #[cfg(unix)]
    {
        let user_home = crate::paths::user_home();
        if user_home.as_os_str().is_empty() {
            return Ok(Vec::new());
        }
        let dirs = candidate_bin_dirs(&user_home);
        uninstall_cli_from_dirs(&dirs)
    }
    #[cfg(windows)]
    {
        let exe = resolved_executable()?;
        if unregister_exe_windows(&exe)? {
            Ok(vec![exe])
        } else {
            Ok(Vec::new())
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(Vec::new())
    }
}

// ---- Unix implementation -----------------------------------------------------

#[cfg(unix)]
fn is_writable_dir(dir: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    if !dir.is_dir() {
        return false;
    }
    let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `cpath` is a valid NUL-terminated path.
    unsafe { libc::access(cpath.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(unix)]
fn candidate_bin_dirs(user_home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if !user_home.as_os_str().is_empty() {
        dirs.push(user_home.join(".local/bin"));
    }
    #[cfg(target_os = "macos")]
    for system_dir in [Path::new("/opt/homebrew/bin"), Path::new("/usr/local/bin")] {
        if is_writable_dir(system_dir) && !dirs.iter().any(|d| d == system_dir) {
            dirs.push(system_dir.to_path_buf());
        }
    }
    dirs
}

#[cfg(unix)]
fn is_codeany_owned_symlink(dst: &Path) -> bool {
    let Ok(target) = std::fs::read_link(dst) else {
        return false;
    };
    if target
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("codeany"))
    {
        return true;
    }
    target.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s.eq_ignore_ascii_case("CodeAny.app") || s == ".codeany"
    })
}

#[cfg(unix)]
fn same_file_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

#[cfg(unix)]
fn install_cli_into_dirs(exe: &Path, dirs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut installed = Vec::new();
    for dir in dirs {
        if std::fs::create_dir_all(dir).is_err() {
            continue;
        }
        let dst = dir.join("codeany");
        if same_file_path(&dst, exe) {
            installed.push(dst);
            continue;
        }
        match std::fs::symlink_metadata(&dst) {
            Err(_) => {
                std::os::unix::fs::symlink(exe, &dst)
                    .with_context(|| format!("symlink {} -> {}", dst.display(), exe.display()))?;
                installed.push(dst);
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                if std::fs::read_link(&dst).ok().as_deref() == Some(exe) {
                    installed.push(dst);
                    continue;
                }
                if is_codeany_owned_symlink(&dst) {
                    std::fs::remove_file(&dst)?;
                    std::os::unix::fs::symlink(exe, &dst)
                        .with_context(|| format!("symlink {} -> {}", dst.display(), exe.display()))?;
                    installed.push(dst);
                }
            }
            Ok(_) => {
                // Regular file/directory not owned by us — never clobber.
            }
        }
    }
    Ok(installed)
}

#[cfg(unix)]
fn uninstall_cli_from_dirs(dirs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for dir in dirs {
        let dst = dir.join("codeany");
        let Ok(meta) = std::fs::symlink_metadata(&dst) else {
            continue;
        };
        if meta.file_type().is_symlink() && is_codeany_owned_symlink(&dst) {
            std::fs::remove_file(&dst)?;
            removed.push(dst);
        }
    }
    Ok(removed)
}

#[cfg(unix)]
fn installed_cli_paths(dirs: &[PathBuf], exe: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in dirs {
        let dst = dir.join("codeany");
        let Ok(meta) = std::fs::symlink_metadata(&dst) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            if is_codeany_owned_symlink(&dst)
                && std::fs::metadata(&dst).is_ok()
            {
                out.push(dst);
            }
        } else if let Some(exe) = exe
            && same_file_path(&dst, exe)
        {
            out.push(dst);
        }
    }
    out
}

#[cfg(unix)]
fn is_dir_in_path(dir: &Path) -> bool {
    let check = |raw: &std::ffi::OsStr| {
        std::env::split_paths(raw).any(|entry| same_file_path(&entry, dir))
    };
    if std::env::var_os("PATH").as_deref().is_some_and(check) {
        return true;
    }
    agl::shellenv::var("PATH")
        .as_deref()
        .map(std::ffi::OsStr::new)
        .is_some_and(check)
}

// ---- Windows implementation --------------------------------------------------

#[cfg(windows)]
fn normalize_win_path(p: &Path) -> String {
    p.to_string_lossy()
        .trim()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase()
}

#[cfg(windows)]
fn is_dir_in_path_windows(dir: &Path) -> bool {
    let want = normalize_win_path(dir);
    if std::env::var_os("PATH")
        .is_some_and(|raw| std::env::split_paths(&raw).any(|p| normalize_win_path(&p) == want))
    {
        return true;
    }
    user_path_windows()
        .ok()
        .is_some_and(|raw| {
            raw.split(';')
                .any(|entry| normalize_win_path(Path::new(entry)) == want)
        })
}

#[cfg(windows)]
fn user_path_windows() -> Result<String> {
    let output = crate::command("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Environment]::GetEnvironmentVariable('Path', 'User')",
        ])
        .output()
        .context("read Windows user PATH")?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(windows)]
fn register_exe_windows(exe: &Path) -> Result<()> {
    let Some(dir) = exe.parent() else {
        return Ok(());
    };
    let current = user_path_windows().unwrap_or_default();
    let want = normalize_win_path(dir);
    if current
        .split(';')
        .any(|entry| normalize_win_path(Path::new(entry)) == want)
    {
        return Ok(());
    }
    let dir_str = dir.to_string_lossy();
    let updated = if current.trim().is_empty() {
        dir_str.into_owned()
    } else {
        format!("{};{}", current.trim_end_matches(';'), dir_str)
    };
    let output = crate::command("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Environment]::SetEnvironmentVariable('Path', $env:CODEANY_NEW_USER_PATH, 'User')",
        ])
        .env("CODEANY_NEW_USER_PATH", updated)
        .output()
        .context("update Windows user PATH")?;
    anyhow::ensure!(
        output.status.success(),
        "failed to update Windows user PATH: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(windows)]
fn unregister_exe_windows(exe: &Path) -> Result<bool> {
    let Some(dir) = exe.parent() else {
        return Ok(false);
    };
    let current = user_path_windows().unwrap_or_default();
    let want = normalize_win_path(dir);
    let entries: Vec<&str> = current
        .split(';')
        .filter(|e| !e.trim().is_empty())
        .collect();
    let filtered: Vec<&str> = entries
        .iter()
        .copied()
        .filter(|entry| normalize_win_path(Path::new(entry)) != want)
        .collect();
    if filtered.len() == entries.len() {
        return Ok(false);
    }
    let updated = filtered.join(";");
    let output = crate::command("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Environment]::SetEnvironmentVariable('Path', $env:CODEANY_NEW_USER_PATH, 'User')",
        ])
        .env("CODEANY_NEW_USER_PATH", updated)
        .output()
        .context("update Windows user PATH")?;
    anyhow::ensure!(
        output.status.success(),
        "failed to update Windows user PATH: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(true)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn install_update_preserve_and_uninstall_symlinks() {
        let root = std::env::temp_dir().join(format!("codeany-cli-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin1 = root.join("bin1");
        let bin2 = root.join("bin2");
        let exe_v1 = root.join("v1/CodeAny.app/Contents/MacOS/codeany");
        let exe_v2 = root.join("v2/CodeAny.app/Contents/MacOS/codeany");
        std::fs::create_dir_all(exe_v1.parent().unwrap()).unwrap();
        std::fs::create_dir_all(exe_v2.parent().unwrap()).unwrap();
        std::fs::write(&exe_v1, b"v1").unwrap();
        std::fs::write(&exe_v2, b"v2").unwrap();

        // Put an unrelated non-symlink binary in bin2 — must never be clobbered.
        std::fs::create_dir_all(&bin2).unwrap();
        std::fs::write(bin2.join("codeany"), b"foreign-binary").unwrap();

        let installed = install_cli_into_dirs(&exe_v1, &[bin1.clone(), bin2.clone()]).unwrap();
        assert_eq!(installed, vec![bin1.join("codeany")]);
        assert_eq!(std::fs::read_link(bin1.join("codeany")).unwrap(), exe_v1);
        assert_eq!(std::fs::read(bin2.join("codeany")).unwrap(), b"foreign-binary");

        // Upgrade to v2 updates the symlink cleanly.
        let upgraded = install_cli_into_dirs(&exe_v2, &[bin1.clone(), bin2.clone()]).unwrap();
        assert_eq!(upgraded, vec![bin1.join("codeany")]);
        assert_eq!(std::fs::read_link(bin1.join("codeany")).unwrap(), exe_v2);

        // Status detects active symlink.
        let active = installed_cli_paths(&[bin1.clone(), bin2.clone()], Some(&exe_v2));
        assert_eq!(active, vec![bin1.join("codeany")]);

        // Uninstall removes CodeAny symlink only, leaving foreign binary intact.
        let removed = uninstall_cli_from_dirs(&[bin1.clone(), bin2.clone()]).unwrap();
        assert_eq!(removed, vec![bin1.join("codeany")]);
        assert!(!bin1.join("codeany").exists());
        assert_eq!(std::fs::read(bin2.join("codeany")).unwrap(), b"foreign-binary");

        // Self-install (when binary itself already lives at bin1/codeany) keeps the binary.
        let self_bin = root.join("self_bin");
        std::fs::create_dir_all(&self_bin).unwrap();
        let self_exe = self_bin.join("codeany");
        std::fs::write(&self_exe, b"real-binary").unwrap();
        let self_installed = install_cli_into_dirs(&self_exe, &[self_bin.clone()]).unwrap();
        assert_eq!(self_installed, vec![self_exe.clone()]);
        assert!(!std::fs::symlink_metadata(&self_exe).unwrap().file_type().is_symlink());

        let _ = std::fs::remove_dir_all(&root);
    }
}
