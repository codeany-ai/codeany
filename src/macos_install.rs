//! Detect when the packaged macOS app was launched from a read-only or
//! temporary location (a mounted `.dmg` or Gatekeeper App Translocation) and
//! offer to install it into `/Applications` (or `~/Applications`) and relaunch.
//!
//! Sparkle cannot replace an app running from a read-only or translocated path,
//! and registering a LaunchAgent pointing there would break as soon as the disk
//! image is ejected or the translocated mount disappears.

use std::{
    ffi::CString,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

#[cfg(feature = "app")]
use std::{
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
};

#[cfg(any(feature = "app", test))]
use anyhow::{Context as _, Result, ensure};
#[cfg(feature = "app")]
use gpui_kit::{App, PromptButton, PromptLevel};

#[cfg(feature = "app")]
static PROMPT_OPEN: AtomicBool = AtomicBool::new(false);

/// Whether `path` sits on a read-only volume (such as a mounted `.dmg`) or
/// inside a Gatekeeper App Translocation mount.
pub fn is_read_only_or_translocated(path: &Path) -> bool {
    is_translocated_path(path) || is_read_only_volume(path)
}

fn is_translocated_path(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "AppTranslocation")
}

fn is_read_only_volume(path: &Path) -> bool {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `cpath` is a valid NUL-terminated path and `stat` is writable.
    if unsafe { libc::statfs(cpath.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    (stat.f_flags & libc::MNT_RDONLY as u32) != 0
}

#[cfg(any(feature = "app", test))]
fn bundle_from_executable(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    if macos.file_name()? != "MacOS" {
        return None;
    }
    let contents = macos.parent()?;
    if contents.file_name()? != "Contents" {
        return None;
    }
    let bundle = contents.parent()?;
    if bundle.extension()? != "app" {
        return None;
    }
    Some(bundle.to_path_buf())
}

#[cfg(any(feature = "app", test))]
fn has_sparkle(bundle: &Path) -> bool {
    bundle
        .join("Contents/Frameworks/Sparkle.framework/Sparkle")
        .is_file()
}

#[cfg(any(feature = "app", test))]
fn is_writable(path: &Path) -> bool {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `cpath` is a valid NUL-terminated path.
    unsafe { libc::access(cpath.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(any(feature = "app", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct MovePlan {
    source: PathBuf,
    dest: PathBuf,
    replaces_existing: bool,
}

#[cfg(any(feature = "app", test))]
impl MovePlan {
    fn folder_label(&self) -> String {
        let Some(parent) = self.dest.parent() else {
            return "/Applications".into();
        };
        if parent == Path::new("/Applications") {
            return "/Applications".into();
        }
        let home = crate::paths::user_home();
        if let Ok(rel) = parent.strip_prefix(&home) {
            return format!("~/{}", rel.display());
        }
        parent.display().to_string()
    }
}

#[cfg(any(feature = "app", test))]
fn choose_destination(
    bundle_name: &std::ffi::OsStr,
    system_apps: &Path,
    user_apps: &Path,
) -> PathBuf {
    let system_dest = system_apps.join(bundle_name);
    let system_ok = is_writable(system_apps) && (!system_dest.exists() || is_writable(&system_dest));
    if system_ok {
        system_dest
    } else {
        user_apps.join(bundle_name)
    }
}

#[cfg(feature = "app")]
fn move_plan() -> Option<MovePlan> {
    let exe = std::env::current_exe().ok()?;
    let source = bundle_from_executable(&exe)?;
    // Only the signed, Sparkle-enabled release bundle should prompt to move.
    if !has_sparkle(&source) || !is_read_only_or_translocated(&source) {
        return None;
    }
    let bundle_name = source.file_name()?;
    let dest = choose_destination(
        bundle_name,
        Path::new("/Applications"),
        &crate::paths::user_home().join("Applications"),
    );
    let source_canon = source.canonicalize().unwrap_or_else(|_| source.clone());
    let dest_canon = dest.canonicalize().unwrap_or_else(|_| dest.clone());
    if source_canon == dest_canon {
        return None;
    }
    Some(MovePlan {
        replaces_existing: dest.exists(),
        source,
        dest,
    })
}

/// If CodeAny is running from a read-only or translocated packaged bundle,
/// show a prompt offering to copy it to Applications and relaunch.
///
/// Returns `true` when the app needs to be moved (whether the prompt was just
/// opened or is already visible), so callers such as the updater can avoid
/// proceeding into Sparkle's dead-end read-only error.
#[cfg(feature = "app")]
pub fn prompt_if_needed(cx: &mut App) -> bool {
    let Some(plan) = move_plan() else {
        return false;
    };
    if PROMPT_OPEN.swap(true, Ordering::AcqRel) {
        return true;
    }
    let Some(window) = cx.active_window().or_else(|| cx.windows().first().copied()) else {
        PROMPT_OPEN.store(false, Ordering::Release);
        return false;
    };
    let scheduled = window.update(cx, |_, window, _| {
        window.on_next_frame(move |window, cx| {
            show_move_prompt(plan, window, cx);
        });
        window.refresh();
    });
    if scheduled.is_err() {
        PROMPT_OPEN.store(false, Ordering::Release);
        return false;
    }
    true
}

#[cfg(feature = "app")]
fn show_move_prompt(plan: MovePlan, window: &mut gpui_kit::Window, cx: &mut App) {
    use crate::i18n::{t, tf};

    let folder = plan.folder_label();
    let title = t("Move CodeAny to Applications?");
    let detail = if plan.replaces_existing {
        tf(
            "CodeAny was opened from a read-only or temporary location and cannot install updates there. Moving it will replace the existing copy in {folder} and relaunch CodeAny from there.",
            &[("folder", folder)],
        )
    } else {
        tf(
            "CodeAny was opened from a read-only or temporary location and cannot install updates there. Moving it to {folder} will relaunch CodeAny from there.",
            &[("folder", folder)],
        )
    };
    let buttons = [
        PromptButton::ok(t("Move to Applications")),
        PromptButton::cancel(t("Not Now")),
    ];
    let answer = window.prompt(PromptLevel::Info, title, Some(&detail), &buttons, cx);
    let window_handle = window.window_handle();
    cx.spawn(async move |cx| {
        if answer.await != Ok(0) {
            PROMPT_OPEN.store(false, Ordering::Release);
            return;
        }
        let stage_plan = plan.clone();
        let staged = cx
            .background_executor()
            .spawn(async move { stage_bundle(&stage_plan) })
            .await;
        let staged = match staged {
            Ok(path) => path,
            Err(err) => {
                report_move_error(&plan, err, window_handle, cx).await;
                return;
            }
        };

        // Save open window layout before stopping the background service.
        cx.update(|_| crate::hub::quitting());

        let dest = plan.dest.clone();
        let finished = cx
            .background_executor()
            .spawn(async move {
                let _ = crate::device_cli::stop_core();
                swap_staged_bundle(&staged, &dest)?;
                spawn_relaunch(&dest)
            })
            .await;
        match finished {
            Ok(()) => {
                cx.update(|cx| cx.quit());
            }
            Err(err) => {
                report_move_error(&plan, err, window_handle, cx).await;
            }
        }
    })
    .detach();
}

#[cfg(feature = "app")]
async fn report_move_error(
    plan: &MovePlan,
    err: anyhow::Error,
    window_handle: gpui_kit::AnyWindowHandle,
    cx: &mut gpui_kit::AsyncApp,
) {
    use crate::i18n::{t, tf};

    eprintln!("codeany: move to Applications failed: {err:#}");
    let title = tf(
        "Could not move CodeAny to {folder}.",
        &[("folder", plan.folder_label())],
    );
    let detail = format!(
        "{}\n\n{err:#}",
        t("Use Finder to copy CodeAny to the Applications folder, relaunch it from there, and try again.")
    );
    let answer = cx.update(|cx| {
        window_handle
            .update(cx, |_, window, cx| {
                window.prompt(
                    PromptLevel::Critical,
                    &title,
                    Some(&detail),
                    &[PromptButton::ok("OK")],
                    cx,
                )
            })
            .ok()
    });
    if let Some(answer) = answer {
        let _ = answer.await;
    }
    PROMPT_OPEN.store(false, Ordering::Release);
}

#[cfg(any(feature = "app", test))]
fn stage_bundle(plan: &MovePlan) -> Result<PathBuf> {
    let dest_dir = plan
        .dest
        .parent()
        .context("destination has no parent directory")?;
    std::fs::create_dir_all(dest_dir)
        .with_context(|| format!("create {}", dest_dir.display()))?;
    let name = plan
        .dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("CodeAny.app");
    let staging = dest_dir.join(format!(".{name}.install.{}.tmp", std::process::id()));
    if staging.exists() {
        let _ = std::fs::remove_dir_all(&staging);
    }

    let output = crate::command("/usr/bin/ditto")
        .arg(&plan.source)
        .arg(&staging)
        .output()
        .context("copy CodeAny bundle with ditto")?;
    if !output.status.success() {
        let _ = std::fs::remove_dir_all(&staging);
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("ditto failed: {}", stderr.trim());
    }
    if !staging.join("Contents/MacOS/codeany").is_file() {
        let _ = std::fs::remove_dir_all(&staging);
        anyhow::bail!("copied bundle is missing Contents/MacOS/codeany");
    }

    // Clear the quarantine attribute so macOS does not translocate the new copy.
    let _ = crate::command("/usr/bin/xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&staging)
        .output();

    Ok(staging)
}

#[cfg(any(feature = "app", test))]
fn swap_staged_bundle(staged: &Path, dest: &Path) -> Result<()> {
    let dest_dir = dest
        .parent()
        .context("destination has no parent directory")?;
    let name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("CodeAny.app");
    let backup = dest_dir.join(format!(".{name}.backup.{}.tmp", std::process::id()));
    if backup.exists() {
        let _ = std::fs::remove_dir_all(&backup);
    }

    let had_existing = dest.exists();
    if had_existing {
        if let Err(err) = std::fs::rename(dest, &backup) {
            let _ = std::fs::remove_dir_all(staged);
            return Err(err)
                .with_context(|| format!("replace existing {}", dest.display()));
        }
    }

    if let Err(err) = std::fs::rename(staged, dest) {
        if had_existing {
            let _ = std::fs::rename(&backup, dest);
        }
        let _ = std::fs::remove_dir_all(staged);
        return Err(err).with_context(|| format!("install {}", dest.display()));
    }

    if had_existing {
        let _ = std::fs::remove_dir_all(&backup);
    }
    ensure!(dest.is_dir(), "installed bundle disappeared");
    Ok(())
}

#[cfg(feature = "app")]
fn spawn_relaunch(dest: &Path) -> Result<()> {
    let pid = std::process::id().to_string();
    crate::command("/bin/sh")
        .args([
            "-c",
            "while kill -0 \"$1\" 2>/dev/null; do sleep 0.05; done; exec /usr/bin/open \"$2\"",
            "_",
            &pid,
        ])
        .arg(dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("relaunch CodeAny from Applications")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_bundle_path_from_executable() {
        let exe = Path::new("/Volumes/CodeAny/CodeAny.app/Contents/MacOS/codeany");
        assert_eq!(
            bundle_from_executable(exe),
            Some(PathBuf::from("/Volumes/CodeAny/CodeAny.app"))
        );
        assert_eq!(
            bundle_from_executable(Path::new("/usr/local/bin/codeany")),
            None
        );
        assert_eq!(
            bundle_from_executable(Path::new("/tmp/CodeAny/Contents/MacOS/codeany")),
            None
        );
    }

    #[test]
    fn detects_app_translocation_paths() {
        let translocated = Path::new(
            "/private/var/folders/ab/cd/T/AppTranslocation/1234-5678/d/CodeAny.app",
        );
        assert!(is_translocated_path(translocated));
        assert!(is_read_only_or_translocated(translocated));
        assert!(!is_translocated_path(Path::new("/Applications/CodeAny.app")));
    }

    #[test]
    fn stages_and_swaps_bundle_atomically() {
        let root = std::env::temp_dir().join(format!(
            "codeany-macos-install-test-{}",
            uuid::Uuid::new_v4()
        ));
        let src = root.join("src/CodeAny.app");
        let apps = root.join("Applications");
        let dest = apps.join("CodeAny.app");
        std::fs::create_dir_all(src.join("Contents/MacOS")).unwrap();
        std::fs::write(src.join("Contents/MacOS/codeany"), b"new-binary").unwrap();

        // Seed an existing older bundle at destination.
        std::fs::create_dir_all(dest.join("Contents/MacOS")).unwrap();
        std::fs::write(dest.join("Contents/MacOS/codeany"), b"old-binary").unwrap();

        let plan = MovePlan {
            source: src,
            dest: dest.clone(),
            replaces_existing: true,
        };
        let staged = stage_bundle(&plan).unwrap();
        swap_staged_bundle(&staged, &dest).unwrap();

        assert!(!staged.exists());
        assert_eq!(
            std::fs::read(dest.join("Contents/MacOS/codeany")).unwrap(),
            b"new-binary"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
