// A GUI app on Windows: no console window opens with it.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// Built without windows, what only they use goes unused.
#![cfg_attr(not(feature = "app"), allow(dead_code, unused_imports))]

#[cfg(feature = "app")]
mod agent_icons;
#[cfg(feature = "app")]
mod agent_panel;
mod agl_bridge;
#[cfg(feature = "app")]
mod autostart;
#[cfg(feature = "app")]
mod background;
mod chat_tabs;
mod db;
mod device_cli;
mod exec;
#[cfg(feature = "app")]
mod file_tree;
mod git;
#[cfg(feature = "app")]
mod git_panel;
mod hub;
#[cfg(feature = "app")]
mod hub_view;
mod i18n;
#[cfg(feature = "app")]
mod icons;
#[cfg(feature = "app")]
mod keymap;
mod mcp;
#[cfg(feature = "app")]
mod model_picker;
#[cfg(feature = "app")]
mod settings;
mod ssh;
#[cfg(feature = "app")]
mod panel_views;
mod paths;
mod peer;
#[cfg(feature = "app")]
mod project_avatar;
mod project_logo;
#[cfg(feature = "app")]
mod project_dialog;
#[cfg(feature = "app")]
mod project_filter;
#[cfg(feature = "app")]
mod project_picker;
mod pty_host;
mod remote;
mod rt;
mod serve;
mod service;
#[cfg(feature = "app")]
mod search_palette;
#[cfg(feature = "app")]
mod style;
#[cfg(feature = "app")]
mod surface_host;
mod live;
mod sync;
#[cfg(feature = "app")]
mod surfaces;
mod tasks;
#[cfg(feature = "app")]
mod terminal;
mod themes;
mod thread_cli;
mod threads;
#[cfg(all(feature = "app", target_os = "macos"))]
mod updater;
/// Sparkle is macOS only; Windows and Linux read the CDN's release feed.
#[cfg(all(feature = "app", not(target_os = "macos")))]
#[path = "online_updater.rs"]
mod updater;
#[cfg(all(test, feature = "app", target_os = "macos"))]
#[allow(dead_code)]
mod online_updater;
#[cfg(feature = "app")]
mod workspace;
#[cfg(feature = "app")]
mod workspace_switcher;

#[cfg(feature = "app")]
use std::path::PathBuf;

#[cfg(feature = "app")]
use gpui_kit::*;

/// A command to run out of sight. Windows opens a console window for every
/// console program a GUI app starts, unless told not to: one flashes up and
/// takes the keyboard each time `git` or the like runs.
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[allow(unused_mut)]
    let mut command = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}


#[cfg(feature = "app")]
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
        CheckForUpdates,
        OpenSurface,
        Search,
    ]
);

/// Set when the updater runs, so the menu offers "Check for Updates…".
#[cfg(feature = "app")]
struct UpdaterRunning;
#[cfg(feature = "app")]
impl Global for UpdaterRunning {}

/// The menu bar, in the current language; set again when it changes.
#[cfg(feature = "app")]
pub fn set_app_menus(cx: &mut App) {
    use i18n::t;
    let mut app_menu = vec![MenuItem::action(t("Settings…"), OpenSettings)];
    #[cfg(target_os = "macos")]
    if cx.has_global::<UpdaterRunning>() {
        app_menu.push(MenuItem::action(t("Check for Updates…"), CheckForUpdates));
    }
    app_menu.push(MenuItem::separator());
    if background::enabled() {
        // ⌘Q leaves it running; this one stops it.
        app_menu.push(MenuItem::action(t("Close CodeAny Windows"), Quit));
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
            MenuItem::action(t("Open a Surface…"), OpenSurface),
            MenuItem::action(t("Toggle Terminal"), ToggleTerminal),
            MenuItem::separator(),
            MenuItem::action(t("Refresh"), RefreshProject),
        ]),
        // As Termany's: windows have a menu of their own.
        Menu::new(t("Window")).items([
            MenuItem::action(t("New Window"), NewWindow),
            MenuItem::separator(),
            MenuItem::action(t("Minimize"), Minimize),
        ]),
    ]);
}

fn main() {
    // `ssh` asking for a server's password (see `ssh::askpass`).
    if let Some(code) = ssh::askpass() {
        std::process::exit(code);
    }
    // Agents and computer use run as CodeAny itself (see `agl_bridge::set_home`);
    // those launches come back here first.
    if let Some(code) = agl::app::hold_from_args() {
        std::process::exit(code);
    }
    // Started from a terminal (`make dev`), leave it: an interactive login
    // shell agl runs to read PATH would otherwise take the terminal's
    // foreground and keep it, so Ctrl-C stops reaching the terminal. Done
    // here, before any thread exists, so children still start with
    // posix_spawn: forking this multithreaded app crashes the child on macOS.
    // From Finder there is no terminal, and this changes nothing.
    #[cfg(unix)]
    // SAFETY: setsid only changes this process's session; no threads yet.
    unsafe {
        libc::setsid();
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("help" | "--help" | "-h")) {
        println!("codeany {}\n\n{}", env!("CARGO_PKG_VERSION"), thread_cli::USAGE);
        std::process::exit(0);
    }
    // `codeany devices|send|fetch`: an agent reaching the other devices.
    if args.first().is_some_and(|a| device_cli::is_command(a)) {
        std::process::exit(device_cli::run_cli(&args));
    }
    // `codeany threads|run|…`: threads here or on another device.
    if args.first().is_some_and(|a| thread_cli::is_command(a)) {
        std::process::exit(thread_cli::run(&args));
    }
    // `codeany mcp`: those commands as tools, for another agent.
    if args.first().map(String::as_str) == Some("mcp") {
        std::process::exit(mcp::run());
    }
    // `codeany service install|…`: `codeany serve` at boot.
    if args.first().map(String::as_str) == Some("service") {
        std::process::exit(service::run(&args));
    }
    // `codeany serve`: the engine without a window.
    if args.first().map(String::as_str) == Some("serve") {
        std::process::exit(serve::run());
    }
    if args.first().map(String::as_str) == Some("link") {
        agl_bridge::set_home();
        std::process::exit(remote::serve_cli(&args));
    }
    #[cfg(feature = "app")]
    run_app();
    // Built without windows: a command it does not know.
    #[cfg(not(feature = "app"))]
    {
        eprintln!("codeany {} (no windows in this build)\n\n{}", env!("CARGO_PKG_VERSION"), thread_cli::USAGE);
        std::process::exit(if args.is_empty() { 0 } else { 2 });
    }
}

/// The app: windows over the engine.
#[cfg(feature = "app")]
fn run_app() {
    // The app runs the engine: one already running here shows its window
    // instead, and `codeany serve` steps aside for it.
    let _engine_lock = match serve::lock() {
        Ok(lock) => lock,
        Err(err) => match device_cli::open_running() {
            device_cli::Running::ShowedWindow => std::process::exit(0),
            device_cli::Running::Yielded => {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                loop {
                    match serve::lock() {
                        Ok(lock) => break lock,
                        Err(err) if std::time::Instant::now() > deadline => {
                            eprintln!("codeany: {err}");
                            std::process::exit(1);
                        }
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
                    }
                }
            }
            device_cli::Running::NoAnswer(why) => {
                eprintln!("codeany: {err} ({why})");
                std::process::exit(1);
            }
        },
    };

    let initial_root = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .and_then(|path| path.canonicalize().ok())
        .filter(|path| path.is_dir());

    agl_bridge::set_home();
    // The interface language, before anything is drawn.
    i18n::apply(i18n::preference_from_setting(
        db::Db::open(&paths::database()).ok().and_then(|db| db.setting::<Option<String>>("language")).flatten(),
    ));
    // Start agl early: it reads the login shell's PATH.
    agl_bridge::start_local();
    remote::init();

    let app = gpui_kit::application();
    #[cfg(target_os = "macos")]
    app.on_reopen(|cx| {
        if cx.windows().is_empty() {
            background::show(cx);
        }
    });

    app
        .with_assets(style::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            style::init_window_themes(cx);

            terminal::init(cx);
            model_picker::init(cx);
            // Last: it keeps the bindings above and adds the rebindable ones.
            keymap::init(cx);

            device_cli::start(cx, background::show);

            cx.on_action(|_: &Quit, cx| background::quit(cx));
            cx.on_action(|_: &QuitCompletely, cx| cx.quit());
            cx.on_app_quit(|_| {
                // The windows closing now are the ones to open next time.
                hub::quitting();
                async {
                    // The last save may still be on its way to the disk.
                    db::flush();
                    agl_bridge::shutdown();
                }
            })
            .detach();
            #[cfg(target_os = "macos")]
            if let Err(err) = autostart::migrate_legacy_entry() {
                eprintln!("codeany: could not migrate the login item: {err:#}");
            }
            if updater::start(cx) {
                cx.set_global(UpdaterRunning);
                cx.on_action(|_: &CheckForUpdates, _| updater::check());
            }
            set_app_menus(cx);

            // Linux has no dock to keep an app with no window within reach:
            // closing the last one quits, unless CodeAny keeps running in the
            // background (starting it again shows the window).
            #[cfg(target_os = "linux")]
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() && !background::enabled() {
                    cx.quit();
                }
            })
            .detach();

            cx.on_action(|_: &NewWindow, cx| workspace::open_new_window(cx));
            cx.on_action(|_: &Minimize, cx| {
                if let Some(window) = cx.active_window() {
                    window.update(cx, |_, window, _| window.minimize_window()).ok();
                }
            });

            // The windows open when CodeAny quit, each on its workspace; the
            // folder asked for opens in the first.
            let restore = hub::hub(cx).read(cx).shared().borrow().windows_to_restore();
            let mut restore = restore.into_iter();
            workspace::open_main_window(initial_root.clone(), restore.next(), cx);
            for id in restore {
                workspace::open_main_window(None, Some(id), cx);
            }
            cx.activate(true);
        });
}
