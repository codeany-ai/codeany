//! CodeAny keeps running without a window: the engine it runs (threads,
//! scheduled tasks, background tasks, the other devices' requests) goes on
//! when the windows close or the app is quit, unless the person turned
//! that off or quits completely. Opening CodeAny again shows its windows.

use gpui_kit::*;

const SETTING: &str = "run_in_background";

/// Whether quitting and closing the last window leave CodeAny running.
pub fn enabled() -> bool {
    crate::db::Db::open(&crate::paths::database())
        .ok()
        .and_then(|db| db.setting::<bool>(SETTING))
        .unwrap_or(true)
}

pub fn set_enabled(on: bool) {
    if let Ok(db) = crate::db::Db::open(&crate::paths::database()) {
        db.set_setting(SETTING, &on);
    }
}

/// Quit the desktop; the background preference controls the service.
pub fn quit(cx: &mut App) {
    if enabled() {
        crate::device_cli::stop_desktop_listener();
        crate::hub::quitting();
        cx.quit();
    } else {
        quit_completely(cx);
    }
}

pub fn quit_completely(cx: &mut App) {
    crate::device_cli::stop_desktop_listener();
    crate::hub::quitting();
    if let Err(err) = crate::device_cli::stop_core() {
        eprintln!("codeany: stopping the background service: {err:#}");
    }
    cx.quit();
}

/// Show CodeAny again: the windows it had, or a new one.
pub fn show(cx: &mut App) {
    crate::hub::showing();
    if !cx.windows().is_empty() {
        if let Some(window) = cx.windows().first().copied() {
            window.update(cx, |_, window, _| window.activate_window()).ok();
        }
        cx.activate(true);
        return;
    }
    let restore = crate::hub::hub(cx).read(cx).shared().borrow().windows_to_restore();
    if restore.is_empty() {
        crate::workspace::open_new_window(cx);
    } else {
        for id in restore {
            crate::workspace::open_main_window(None, Some(id), cx);
        }
    }
    cx.activate(true);
}
