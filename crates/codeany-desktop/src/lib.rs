//! CodeAny desktop shell (GPUI): windows, panels, interactive approvals, and
//! local host bridges running on top of `codeany-core`.

use std::path::PathBuf;

use gpui_kit::*;

// Re-export pure core modules so desktop UI files keep concise `crate::…` paths.
pub use codeany_core::{
    agl_bridge, browser_host, chat_tabs, command, db, desktop_devices, exec, fastclaw, git,
    grok_bot, i18n, ids, imc, live, paths, peer, power, project_logo, pty_host, remote, rt,
    script_connect, serve, server_updater, service, ssh, ssh_migration, sync, tasks, themes,
    thread_map, usage,
};
pub use codeany_cli::{connector_cli, peer_cli, task_cli, term_cli, thread_cli};
pub use codeany_mcp as mcp;

pub mod bot_avatars {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex, OnceLock},
    };
    use gpui_kit::{Hsla, Image, ImageFormat, Rgba};

    pub use codeany_core::bot_avatars::*;

    pub fn hsla_to_hex(color: Hsla) -> String {
        let rgba: Rgba = color.into();
        let r = (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u8;
        let g = (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u8;
        let b = (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u8;
        format!("#{r:02x}{g:02x}{b:02x}")
    }

    /// Cached GPUI SVG image for a mascot shape + foreground color + style.
    pub fn image(shape: &AvatarShape, color: &ThemeColor, style: AvatarStyle) -> Arc<Image> {
        static CACHE: OnceLock<Mutex<HashMap<(&'static str, &'static str, AvatarStyle), Arc<Image>>>> =
            OnceLock::new();
        let cache = CACHE.get_or_init(Default::default);
        let key = (shape.id, color.id, style);
        if let Some(img) = cache.lock().unwrap().get(&key) {
            return img.clone();
        }
        let svg = render_svg(shape, color, &key.2);
        let img = Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes()));
        cache.lock().unwrap().insert(key, img.clone());
        img
    }
}

pub mod bots {
    use gpui_kit::component::ActiveTheme as _;
    use gpui_kit::*;

    pub use codeany_core::bots::*;

    /// A lively bouncing + wiggling bot avatar shown while the bot is actively
    /// working on a reply.
    pub fn working_avatar(
        face: &str,
        seed: &str,
        size: Pixels,
        anim_id: impl Into<ElementId>,
        cx: &App,
    ) -> AnyElement {
        let dark = cx.theme().is_dark();
        let mascot = crate::bot_avatars::parse(face);
        let anim_id = anim_id.into();
        let box_w = size + px(4.);
        let box_h = size + px(6.);

        const TILT_STEPS: [i8; 7] = [-12, -8, -4, 0, 4, 8, 12];

        let animated: AnyElement = if let Some((shape, color)) = mascot {
            div()
                .flex()
                .items_center()
                .justify_center()
                .with_animation(
                    anim_id,
                    Animation::new(std::time::Duration::from_millis(1200)).repeat(),
                    move |el, delta| {
                        let phase = delta * std::f32::consts::TAU;
                        let hop = phase.sin().abs();
                        let lift = hop.powf(0.85) * 4.5;
                        let sway = phase.cos() * 1.4;
                        let raw_deg = (phase.sin() * 12.0).round() as i8;
                        let deg = TILT_STEPS
                            .into_iter()
                            .min_by_key(|step| (step - raw_deg).abs())
                            .unwrap_or(0);
                        let image = crate::bot_avatars::image(
                            shape,
                            color,
                            crate::bot_avatars::AvatarStyle::Tilted { dark, deg },
                        );
                        el.size(size)
                            .mb(px(lift))
                            .ml(px(sway))
                            .child(img(image).size(size).object_fit(ObjectFit::Contain))
                    },
                )
                .into_any_element()
        } else {
            let icon = avatar(face, seed, size, cx);
            div()
                .flex()
                .items_center()
                .justify_center()
                .child(icon)
                .with_animation(
                    anim_id,
                    Animation::new(std::time::Duration::from_millis(1200)).repeat(),
                    move |el, delta| {
                        let phase = delta * std::f32::consts::TAU;
                        let lift = phase.sin().abs().powf(0.85) * 4.5;
                        let sway = phase.cos() * 1.4;
                        el.mb(px(lift)).ml(px(sway))
                    },
                )
                .into_any_element()
        };

        div()
            .w(box_w)
            .h(box_h)
            .flex_none()
            .flex()
            .items_end()
            .justify_center()
            .child(animated)
            .into_any_element()
    }

    /// A bot's face: its built-in mascot avatar, or its legacy emoji on a tinted disc of `size`.
    pub fn avatar(face: &str, seed: &str, size: Pixels, cx: &App) -> Div {
        let theme = cx.theme();
        if let Some((shape, color)) = crate::bot_avatars::parse(face) {
            let image = crate::bot_avatars::image(
                shape,
                color,
                crate::bot_avatars::AvatarStyle::Compact { dark: theme.is_dark() },
            );
            return div()
                .size(size)
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .child(img(image).size(size).object_fit(ObjectFit::Contain));
        }
        let hue = seed.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)) % 360;
        let tint = hsla(hue as f32 / 360., 0.55, if theme.is_dark() { 0.32 } else { 0.86 }, 1.);
        div()
            .size(size)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(tint)
            .text_size(size * 0.58)
            .line_height(size)
            .child(SharedString::from(face.to_string()))
    }
}

pub mod connany {
    use std::{
        collections::HashMap,
        sync::{Arc, LazyLock, Mutex},
    };

    pub use codeany_core::connany::*;

    pub fn icon_image(name: &str, dark: bool) -> Option<Arc<gpui_kit::Image>> {
        static IMAGES: LazyLock<Mutex<HashMap<(String, bool), Arc<gpui_kit::Image>>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        let key = (name.to_string(), dark);
        if let Some(img) = IMAGES.lock().unwrap().get(&key) {
            return Some(img.clone());
        }
        let path = icon_cache_path(name)?;
        let svg = std::fs::read_to_string(path).ok()?;
        let ink = if dark { "#f4f4f5" } else { "#18181b" };
        let themed = if svg.contains("currentColor") {
            svg.replace("currentColor", ink)
        } else {
            svg
        };
        let image = Arc::new(gpui_kit::Image::from_bytes(
            gpui_kit::ImageFormat::Svg,
            themed.into_bytes(),
        ));
        IMAGES.lock().unwrap().insert(key, image.clone());
        Some(image)
    }
}

pub mod desktop_core {
    pub use codeany_core::desktop_core::*;

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ServiceUpgradeStatus(pub Option<PendingServiceUpgrade>);

    impl gpui_kit::Global for ServiceUpgradeStatus {}
}

pub mod hub {
    pub use codeany_core::hub::*;
    pub use crate::hub_view::{Hub, hub};
}

pub mod threads {
    use std::path::PathBuf;

    pub use codeany_core::threads::*;

    /// Save an image pasted into the composer under `~/.codeany/images`.
    /// Formats agents may not read (TIFF, BMP, …) are converted to PNG.
    pub fn save_pasted_image(image: &gpui_kit::Image) -> Option<PathBuf> {
        use gpui_kit::ImageFormat;
        let (bytes, ext) = match image.format {
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::Webp => {
                (image.bytes.clone(), image.format.extension())
            }
            _ => {
                let decoded = image::load_from_memory(&image.bytes).ok()?;
                let mut png = std::io::Cursor::new(Vec::new());
                decoded.write_to(&mut png, image::ImageFormat::Png).ok()?;
                (png.into_inner(), "png")
            }
        };
        let dir = images_dir()?;
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join(format!("paste-{}.{ext}", uuid::Uuid::new_v4()));
        std::fs::write(&path, bytes).ok()?;
        Some(path)
    }
}

pub mod device_cli {
    use std::{collections::HashSet, sync::Mutex};

    use futures::StreamExt as _;
    use gpui_kit::*;

    use crate::i18n::{t, tf};
    pub use codeany_core::device_cli::*;

    static ALWAYS: Mutex<Option<HashSet<u64>>> = Mutex::new(None);

    pub type Listener = (
        futures::channel::mpsc::UnboundedReceiver<Ask>,
        futures::channel::mpsc::UnboundedReceiver<WindowAction>,
    );

    /// Attach the desktop window listener (`window.json`) to the GPUI app;
    /// `open_window` shows a window when CodeAny is started again.
    pub fn attach(
        cx: &mut App,
        listener: Option<Listener>,
        open_window: impl Fn(&mut App) + 'static,
    ) {
        let Some((mut asks, mut windows)) = listener else { return };
        cx.spawn(async move |cx| {
            while let Some(ask) = asks.next().await {
                cx.update(|cx| authorize(ask, cx));
            }
        })
        .detach();
        cx.spawn(async move |cx| {
            while let Some(action) = windows.next().await {
                cx.update(|cx| match action {
                    WindowAction::Show => open_window(cx),
                    WindowAction::Close => {
                        stop_desktop_listener();
                        crate::hub::quitting();
                        cx.quit();
                    }
                });
            }
        })
        .detach();
    }

    fn authorize(ask: Ask, cx: &mut App) {
        if let Command::ApproveAutomation { kind, target, label, tool } = &ask.command {
            let is_browser = kind == "browser_site";
            let message = if is_browser {
                tf("Allow browser access to {target}?", &[("target", label.clone())])
            } else {
                tf("Allow Computer Use in {target}?", &[("target", label.clone())])
            };
            let detail = if is_browser {
                tf(
                    "An agent wants to run `{tool}` on {target} in your Chrome browser.",
                    &[("tool", tool.clone()), ("target", target.clone())],
                )
            } else {
                tf(
                    "An agent wants to run `{tool}` in {target} on this Mac.",
                    &[("tool", tool.clone()), ("target", label.clone())],
                )
            };
            let Some(window) = cx.active_window().or_else(|| cx.windows().first().copied()) else {
                let _ = ask.reply.send(Err("no CodeAny window is open to ask the person".into()));
                return;
            };
            let buttons = vec![
                PromptButton::ok(t("Allow once")),
                PromptButton::new(t("Allow for session")),
                PromptButton::new(t("Always allow")),
                PromptButton::cancel(t("Deny")),
            ];
            cx.activate(true);
            let answer = window.update(cx, |_, window, cx| {
                window.prompt(PromptLevel::Info, &message, Some(&detail), &buttons, cx)
            });
            let Ok(answer) = answer else {
                let _ = ask.reply.send(Err("no CodeAny window is open to ask the person".into()));
                return;
            };
            cx.spawn(async move |_| {
                let result = match answer.await {
                    Ok(0) => Ok("allow".to_string()),
                    Ok(1) => Ok("allow_session".to_string()),
                    Ok(2) => Ok("allow_always".to_string()),
                    _ => Err("the person declined".to_string()),
                };
                let _ = ask.reply.send(result);
            })
            .detach();
            return;
        }
        let thread = ask.thread.and_then(|id| {
            let hub = crate::hub::hub(cx);
            let shared = hub.read(cx).shared();
            let s = shared.borrow();
            s.thread(id).map(|t| (id, t.title.clone()))
        });
        let id = thread.as_ref().map(|(id, _)| *id);
        if id.is_some_and(|id| ALWAYS.lock().unwrap().as_ref().is_some_and(|s| s.contains(&id))) {
            let _ = ask.reply.send(Ok("allow".into()));
            return;
        }
        let (message, detail) = match &ask.command {
            Command::Send { local, remote, .. } => (
                tf(
                    "Send “{file}” to {device}?",
                    &[
                        ("file", file_name(local).unwrap_or_default()),
                        ("device", ask.device.clone()),
                    ],
                ),
                tf(
                    "An agent asks to copy {local} to {remote} on {device}.",
                    &[
                        ("local", local.display().to_string()),
                        ("remote", remote.clone()),
                        ("device", ask.device.clone()),
                    ],
                ),
            ),
            Command::Fetch { local, remote, .. } => (
                tf(
                    "Fetch “{file}” from {device}?",
                    &[
                        ("file", remote.rsplit('/').next().unwrap_or(remote).to_string()),
                        ("device", ask.device.clone()),
                    ],
                ),
                tf(
                    "An agent asks to copy {remote} on {device} to {local}.",
                    &[
                        ("local", local.display().to_string()),
                        ("remote", remote.clone()),
                        ("device", ask.device.clone()),
                    ],
                ),
            ),
            _ => unreachable!(),
        };
        let detail = match &thread {
            Some((_, title)) => format!(
                "{detail}\n{}",
                tf("Thread: {title}", &[("title", crate::threads::display_title(title))])
            ),
            None => detail,
        };
        let Some(window) = cx.active_window().or_else(|| cx.windows().first().copied()) else {
            let _ = ask.reply.send(Err("no CodeAny window is open to ask the person".into()));
            return;
        };
        let mut buttons = vec![PromptButton::ok(t("Allow"))];
        if id.is_some() {
            buttons.push(PromptButton::new(t("Always allow in this thread")));
        }
        buttons.push(PromptButton::cancel(t("Deny")));
        let always_ix = if id.is_some() { Some(1) } else { None };
        let deny_ix = buttons.len() - 1;
        cx.activate(true);
        let answer = window.update(cx, |_, window, cx| {
            window.prompt(PromptLevel::Info, &message, Some(&detail), &buttons, cx)
        });
        let Ok(answer) = answer else {
            let _ = ask.reply.send(Err("no CodeAny window is open to ask the person".into()));
            return;
        };
        cx.spawn(async move |_| {
            let result = match answer.await {
                Ok(ix) if ix == deny_ix => Err("the person declined".to_string()),
                Ok(ix) => {
                    if Some(ix) == always_ix
                        && let Some(id) = id
                    {
                        ALWAYS.lock().unwrap().get_or_insert_with(HashSet::new).insert(id);
                    }
                    Ok("allow".to_string())
                }
                Err(_) => Err("the person declined".to_string()),
            };
            let _ = ask.reply.send(result);
        })
        .detach();
    }
}

mod agent_icons;
mod agent_panel;
mod autostart;
mod background;
mod bot_dialog;
mod im_channel_dialog;
mod file_tree;
mod git_panel;
mod hub_view;
mod icons;
mod image_clipboard;
mod keymap;
#[cfg(target_os = "macos")]
mod macos_install;
mod mermaid_view;
mod model_picker;
mod panel_views;
mod products;
mod project_avatar;
mod project_dialog;
mod project_filter;
mod project_picker;
mod search_palette;
mod settings;
mod style;
mod surface_host;
mod surfaces;
mod terminal;
mod terminal_workspace;
#[cfg(target_os = "macos")]
mod updater;
#[cfg(not(target_os = "macos"))]
#[path = "online_updater.rs"]
mod updater;
#[cfg(all(test, target_os = "macos"))]
#[allow(dead_code)]
mod online_updater;
mod usage_panel;
mod workspace;
mod workspace_switcher;

actions!(
    codeany,
    [
        Quit,
        QuitCompletely,
        NewWindow,
        Minimize,
        OpenFolder,
        Save,
        CloseTab,
        ToggleSidebar,
        ToggleGitPanel,
        ToggleThreadMap,
        ToggleTerminal,
        RefreshProject,
        OpenEditor,
        NewThread,
        NewTab,
        ReopenTab,
        NextTab,
        PrevTab,
        SelectTab1,
        SelectTab2,
        SelectTab3,
        SelectTab4,
        SelectTab5,
        SelectTab6,
        SelectTab7,
        SelectTab8,
        SelectLastTab,
        OpenSettings,
        OpenUsage,
        CheckForUpdates,
        OpenSurface,
        Search,
    ]
);

/// Set when the updater runs, so the menu offers "Check for Updates…".
struct UpdaterRunning;
impl Global for UpdaterRunning {}

/// The menu bar, in the current language; set again when it changes.
pub fn set_app_menus(cx: &mut App) {
    use i18n::t;
    let mut app_menu = vec![
        MenuItem::action(t("Settings…"), OpenSettings),
        MenuItem::action(t("Usage…"), OpenUsage),
    ];
    #[cfg(target_os = "macos")]
    if cx.has_global::<UpdaterRunning>() {
        app_menu.push(MenuItem::action(t("Check for Updates…"), CheckForUpdates));
    }
    app_menu.push(MenuItem::separator());
    if background::enabled() {
        app_menu.push(MenuItem::action(t("Quit CodeAny"), Quit));
        app_menu.push(MenuItem::action(t("Quit CodeAny Completely"), QuitCompletely));
    } else {
        app_menu.push(MenuItem::action(t("Quit CodeAny"), Quit));
    }
    cx.set_menus([
        Menu::new("CodeAny").items(app_menu),
        Menu::new(t("File")).items([
            MenuItem::action(t("New Thread"), NewThread),
            MenuItem::action(t("Open Folder…"), OpenFolder),
            MenuItem::action(t("Save"), Save),
            MenuItem::action(t("Close Tab"), CloseTab),
        ]),
        Menu::new(t("View")).items([
            MenuItem::action(t("Open Editor Window"), OpenEditor),
            MenuItem::separator(),
            MenuItem::action(t("Toggle Sidebar"), ToggleSidebar),
            MenuItem::action(t("Toggle Git Changes"), ToggleGitPanel),
            MenuItem::action(t("Toggle Thread Map"), ToggleThreadMap),
            MenuItem::action(t("Open a Surface…"), OpenSurface),
            MenuItem::action(t("Toggle Terminal"), ToggleTerminal),
            MenuItem::separator(),
            MenuItem::action(t("Refresh"), RefreshProject),
        ]),
        Menu::new(t("Window")).items([
            MenuItem::action(t("New Window"), NewWindow),
            MenuItem::separator(),
            MenuItem::action(t("Minimize"), Minimize),
        ]),
    ]);
}

/// Startup can fail before there is a workspace window to host a prompt.
fn desktop_startup_error(detail: String) -> ! {
    eprintln!("codeany: {detail}");
    gpui_kit::application().run(move |cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(480.), px(280.)), cx)),
            ..Default::default()
        };
        if let Err(err) = cx.open_window(options, move |window, cx| {
            window.set_window_title("CodeAny");
            window.on_next_frame(move |window, cx| {
                let answer = window.prompt(
                    PromptLevel::Critical,
                    "CodeAny",
                    Some(&detail),
                    &[PromptButton::ok("OK")],
                    cx,
                );
                cx.spawn(async move |_| {
                    let _ = answer.await;
                    std::process::exit(1);
                })
                .detach();
            });
            cx.new(|_| Empty)
        }) {
            eprintln!("codeany: could not show the startup error: {err:#}");
            std::process::exit(1);
        }
        cx.on_window_closed(|_, _| std::process::exit(1)).detach();
        cx.activate(true);
    });
    std::process::exit(1)
}

/// The desktop app: windows over the `codeany-core` background engine.
pub fn run_app() {
    serve::raise_nofile_limit();
    std::thread::spawn(|| {
        codeany_core::sync_builtin_skills();
        codeany_core::cli_install::sync_global_integrations();
    });
    let window_lock = match device_cli::acquire_or_reopen_window() {
        Ok(device_cli::WindowStartup::Acquired(lock)) => lock,
        Ok(device_cli::WindowStartup::Reopened) => return,
        Err(err) => desktop_startup_error(format!("{err:#}")),
    };
    // Publish `window.json` as soon as we own `window.lock`, before attaching
    // to the background service (which can take several seconds on Windows), so
    // a second launch immediately wakes this instance instead of racing the lock.
    let mut desktop_listener = device_cli::start_desktop_listener();
    let attach_and_snapshot = || -> anyhow::Result<desktop_core::Snapshot> {
        desktop_core::attach()?;
        let value = device_cli::desktop_call("snapshot", serde_json::json!({"deltas":true}))?;
        Ok(serde_json::from_value::<desktop_core::Snapshot>(value)?)
    };
    let initial = match attach_and_snapshot().or_else(|first_err| {
        eprintln!("codeany: initial snapshot failed ({first_err:#}); retrying attach");
        std::thread::sleep(std::time::Duration::from_millis(200));
        attach_and_snapshot()
    }) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            device_cli::stop_desktop_listener();
            drop(window_lock);
            desktop_startup_error(format!("Could not open CodeAny.\n\n{err:#}"))
        }
    };
    // If `codeany service stop` asked the window to close while attaching, exit
    // cleanly without flashing a window.
    if let Some((_, windows)) = desktop_listener.as_mut() {
        while let Ok(action) = windows.try_recv() {
            if matches!(action, device_cli::WindowAction::Close) {
                device_cli::stop_desktop_listener();
                drop(window_lock);
                return;
            }
        }
    }
    let initial_root = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .and_then(|path| path.canonicalize().ok())
        .filter(|path| path.is_dir());

    i18n::apply(i18n::preference_from_setting(
        db::Db::open(&paths::database())
            .ok()
            .and_then(|db| db.setting::<Option<String>>("language"))
            .flatten(),
    ));

    let app = gpui_kit::application();
    #[cfg(target_os = "macos")]
    app.on_reopen(|cx| {
        if cx.windows().is_empty() {
            background::show(cx);
        }
    });

    app.with_assets(style::Assets).run(move |cx| {
        gpui_kit::init(cx);
        style::init_window_themes(cx);
        hub_view::init(initial, cx);

        terminal::init(cx);
        model_picker::init(cx);
        keymap::init(cx);

        device_cli::attach(cx, desktop_listener, background::show);

        cx.on_action(|_: &Quit, cx| background::quit(cx));
        cx.on_action(|_: &QuitCompletely, cx| background::quit_completely(cx));
        cx.on_app_quit(|_| {
            device_cli::stop_desktop_listener();
            hub::quitting();
            async {}
        })
        .detach();
        #[cfg(target_os = "macos")]
        if let Err(err) = autostart::migrate_legacy_entry() {
            eprintln!("codeany: could not migrate the login item: {err:#}");
        }
        if updater::start(cx) {
            cx.set_global(UpdaterRunning);
            cx.on_action(|_: &CheckForUpdates, cx| updater::check(cx));
        }
        set_app_menus(cx);

        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                background::quit(cx);
            }
        })
        .detach();

        cx.on_action(|_: &NewWindow, cx| workspace::open_new_window(cx));
        cx.on_action(|_: &Minimize, cx| {
            if let Some(window) = cx.active_window() {
                window.update(cx, |_, window, _| window.minimize_window()).ok();
            }
        });

        let restore = hub::hub(cx).read(cx).shared().borrow().windows_to_restore();
        let mut restore = restore.into_iter();
        workspace::open_main_window(initial_root.clone(), restore.next(), cx);
        for id in restore {
            workspace::open_main_window(None, Some(id), cx);
        }
        cx.activate(true);
        #[cfg(target_os = "macos")]
        macos_install::prompt_if_needed(cx);
    });
    device_cli::stop_desktop_listener();
    drop(window_lock);
}
