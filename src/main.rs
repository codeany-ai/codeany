// A GUI app on Windows: no console window opens with it.
#![cfg_attr(all(windows, feature = "app", not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    // `ssh` asking for a server's password (see `codeany_core::ssh::askpass`).
    if let Some(code) = codeany_core::ssh::askpass() {
        std::process::exit(code);
    }
    // Task Scheduler cannot persist an environment block with its action.
    #[cfg(windows)]
    {
        let mut args = std::env::args_os().skip(1);
        if args.next().as_deref() == Some(std::ffi::OsStr::new("serve"))
            && args.next().as_deref() == Some(std::ffi::OsStr::new("--home"))
            && let Some(dir) = args.next()
        {
            // SAFETY: no worker thread has started.
            unsafe {
                std::env::set_var("CODEANY_HOME", dir);
            }
            if args.next().as_deref() == Some(std::ffi::OsStr::new("--background")) {
                unsafe { windows_sys::Win32::System::Console::FreeConsole() };
            }
        }
    }
    if std::env::args().nth(1).as_deref() == Some("--workspace-websocket-monitor") {
        if let Err(err) = codeany_core::remote_workspace::websocket_helper() {
            eprintln!("WebSocket monitor: {err:#}");
            std::process::exit(1);
        }
        return;
    }
    codeany_core::set_server_mode(!cfg!(feature = "app"));
    if std::env::args().nth(1).as_deref() == Some(codeany_core::browser_bridge::NATIVE_HOST_ARG) {
        std::process::exit(codeany_core::browser_bridge::run_native_host());
    }
    codeany_core::agl_bridge::set_home();
    if let Some(code) = codeany_core::agl_bridge::helper_from_args() {
        std::process::exit(code);
    }
    #[cfg(unix)]
    // SAFETY: setsid only changes this process's session; no threads yet.
    unsafe {
        libc::setsid();
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("mcp") {
        std::process::exit(codeany_mcp::run(&args[1..]));
    }
    if let Some(code) = codeany_cli::dispatch(&args) {
        std::process::exit(code);
    }
    #[cfg(feature = "app")]
    codeany_desktop::run_app();
    #[cfg(not(feature = "app"))]
    {
        eprintln!(
            "codeany {} (no windows in this build)\n\n{}",
            env!("CARGO_PKG_VERSION"),
            codeany_cli::USAGE
        );
        std::process::exit(if args.is_empty() { 0 } else { 2 });
    }
}
