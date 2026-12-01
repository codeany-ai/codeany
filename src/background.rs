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

/// Quit, as the menu and ⌘Q ask: close the windows and keep running, or
/// quit for good when running in the background is off.
pub fn quit(cx: &mut App) {
    if !enabled() {
        cx.quit();
        return;
    }
    // The windows closing now are the ones to show again.
    crate::hub::quitting();
    for window in cx.windows() {
        window.update(cx, |_, window, _| window.remove_window()).ok();
    }
    set_in_dock(false);
}

/// Show CodeAny again: the windows it had, or a new one.
pub fn show(cx: &mut App) {
    set_in_dock(true);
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

/// The Dock icon: shown with windows, gone while CodeAny runs without one.
#[cfg(target_os = "macos")]
fn set_in_dock(shown: bool) {
    use objc2::{msg_send, runtime::AnyClass, runtime::AnyObject};
    // NSApplicationActivationPolicyRegular / Accessory.
    let policy: isize = if shown { 0 } else { 1 };
    let Some(class) = AnyClass::get(c"NSApplication") else { return };
    // SAFETY: sharedApplication returns the app object; the policy is one of
    // the documented values, set on the main thread (gpui's).
    unsafe {
        let app: *mut AnyObject = msg_send![class, sharedApplication];
        if !app.is_null() {
            let _: bool = msg_send![app, setActivationPolicy: policy];
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn set_in_dock(_shown: bool) {}
