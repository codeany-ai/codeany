//! `codeany serve`: CodeAny without a window, for a server or a machine in
//! a closet. The same engine the app runs ([`crate::hub::Engine`]) keeps
//! this machine's workspaces and threads, runs their agents and scheduled
//! tasks, and serves them to the user's other devices and to the command
//! here (`codeany threads|run|…`).

use std::{path::PathBuf, rc::Rc};

use serde_json::{Value, json};

use crate::{agl_bridge, db, device_cli, hub, i18n, paths, remote, rt, server_updater};

pub fn pid_file() -> PathBuf {
    paths::home().join("engine.pid")
}

struct PidGuard {
    pid: u32,
}

impl PidGuard {
    fn create() -> Self {
        let path = pid_file();
        let pid = std::process::id();
        let payload = json!({
            "pid": pid,
            "version": env!("CARGO_PKG_VERSION"),
        });
        let _ = agl::config::write_private(&path, &serde_json::to_vec(&payload).unwrap_or_default());
        Self { pid }
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        remove_pid_file_if_pid(self.pid);
    }
}

fn read_owner_file(path: &std::path::Path) -> Option<(u32, Option<String>)> {
    let bytes = std::fs::read(path).ok()?;
    let info: Value = serde_json::from_slice(&bytes).ok()?;
    let pid = info["pid"].as_u64().and_then(|p| u32::try_from(p).ok())?;
    let version = info["version"].as_str().map(ToOwned::to_owned);
    Some((pid, version))
}

pub fn remove_pid_file_if_pid(pid: u32) {
    let path = pid_file();
    if read_owner_file(&path).is_some_and(|(recorded, _)| recorded == pid) {
        let _ = std::fs::remove_file(path);
    }
}

/// Best-effort lookup of the currently alive background service owning this home.
/// Checks `engine.pid` (written immediately on lock acquisition), then `core.json`
/// (written by older releases 0.1.26–0.1.28), then the OS service manager.
pub fn recorded_owner() -> Option<(u32, Option<String>)> {
    for path in [pid_file(), crate::sync::core_file()] {
        if let Some((pid, version)) = read_owner_file(&path)
            && device_cli::pid_alive(pid)
        {
            return Some((pid, version));
        }
    }
    crate::service::running_service_pid()
        .filter(|&pid| device_cli::pid_alive(pid))
        .map(|pid| (pid, None))
}

/// One engine per data folder: two would each take the threads for theirs.
/// Held while the process runs; `Err` when another holds it.
pub fn lock() -> Result<std::fs::File, String> {
    let path = paths::home().join("engine.lock");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "A CodeAny service already owns {}",
            paths::home().display()
        )),
        Err(std::fs::TryLockError::Error(err)) => Err(format!("cannot lock {}: {err}", path.display())),
    }
}

/// macOS LaunchAgents inherit a 256-FD soft limit by default, which is easily
/// exhausted by local/remote sockets, SQLite WAL files, and agent subprocesses.
#[cfg(unix)]
pub fn raise_nofile_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid writable `rlimit` struct.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    for wanted in [16384u64, 10240, 4096] {
        let mut target = wanted as libc::rlim_t;
        if limit.rlim_max != libc::RLIM_INFINITY && target > limit.rlim_max {
            target = limit.rlim_max;
        }
        if limit.rlim_cur >= target {
            return;
        }
        let next = libc::rlimit {
            rlim_cur: target,
            rlim_max: limit.rlim_max,
        };
        // SAFETY: `next` is a valid `rlimit` struct.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &next) } == 0 {
            return;
        }
    }
}

#[cfg(not(unix))]
pub fn raise_nofile_limit() {}

fn launched_by_service_manager() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::env::var("XPC_SERVICE_NAME")
            .ok()
            .is_some_and(|name| !name.is_empty() && name != "0")
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("INVOCATION_ID").is_some_and(|v| !v.is_empty())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// Run until Ctrl-C; the exit code.
pub fn run() -> i32 {
    raise_nofile_limit();
    // Retry briefly on transient `WouldBlock` so a concurrent lock probe from
    // the desktop or service installer never causes a freshly started service
    // to exit spuriously.
    let _lock = {
        let mut acquired = None;
        let mut last_err = String::new();
        for attempt in 0..8 {
            match lock() {
                Ok(guard) => {
                    acquired = Some(guard);
                    break;
                }
                Err(err) => {
                    last_err = err;
                    if attempt < 7 {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
        }
        match acquired {
            Some(guard) => guard,
            None => {
                // If launchd/systemd spawned us while another healthy CodeAny
                // service (e.g. direct-spawned fallback) already owns this home,
                // exit cleanly so KeepAlive/Restart=on-failure does not spin.
                if launched_by_service_manager()
                    && device_cli::desktop_call("hello", Value::Null).is_ok()
                {
                    return 0;
                }
                eprintln!("codeany: {last_err}");
                return 1;
            }
        }
    };
    let _pid_guard = PidGuard::create();
    crate::sync_builtin_skills();
    crate::browser_bridge::start();
    i18n::apply(i18n::preference_from_setting(
        db::Db::open(&paths::database()).ok().and_then(|db| db.setting::<Option<String>>("language")).flatten(),
    ));
    if let Err(err) = crate::ssh::migration::prepare_agent_home() {
        eprintln!("codeany: migrating the server's agent configuration: {err:#}");
        return 1;
    }
    if let Err(err) = agl_bridge::start_local() {
        eprintln!("codeany: {err:#}");
        return 1;
    }
    crate::cli_install::sync_global_integrations();

    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("exe.old"));
    }
    let local = tokio::task::LocalSet::new();
    let code = agl_bridge::runtime().block_on(local.run_until(async move {
        let spawner: rt::Spawner = Rc::new(|future| {
            tokio::task::spawn_local(future);
        });
        let engine = hub::start(spawner, crate::desktop_core::changed);
        crate::desktop_core::start(&engine);
        crate::im_bridge::start(engine.clone());
        // Advertise only after the SDK and this owner's engine can handle
        // requests, including a first connection from an SSH client.
        if let Err(err) = crate::sync::write_core_file().await {
            eprintln!("codeany: could not publish the local services: {err:#}");
            return 1;
        }
        remote::init();
        device_cli::start_headless(engine.clone());
        {
            let engine = engine.clone();
            server_updater::start_background(move || engine.update(|e, _| e.shared().borrow().is_idle()));
        }
        // Prevent idle system sleep while local agent work is active; release
        // shortly after local work finishes (and automatically on shutdown).
        {
            let engine = engine.clone();
            tokio::task::spawn_local(async move {
                const SLEEP_RELEASE_GRACE: std::time::Duration = std::time::Duration::from_secs(5);
                const SLEEP_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
                let mut guard = crate::power::SleepGuard::new();
                let mut clock = crate::desktop_core::subscribe_clock();
                let mut idle_since: Option<std::time::Instant> = None;
                loop {
                    let busy = !engine.update(|e, _| e.shared().borrow().is_idle());
                    if busy {
                        idle_since = None;
                        guard.set_busy(true);
                        let _ = tokio::time::timeout(SLEEP_POLL_INTERVAL, clock.changed()).await;
                    } else {
                        let since = *idle_since.get_or_insert_with(std::time::Instant::now);
                        let elapsed = since.elapsed();
                        if elapsed >= SLEEP_RELEASE_GRACE {
                            guard.set_busy(false);
                            let _ = tokio::time::timeout(SLEEP_POLL_INTERVAL, clock.changed()).await;
                        } else {
                            let _ = tokio::time::timeout(
                                SLEEP_RELEASE_GRACE - elapsed,
                                clock.changed(),
                            )
                            .await;
                        }
                    }
                }
            });
        }
        println!("CodeAny is running. Ctrl-C stops the service.");
        #[cfg(unix)]
        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sig) => { sig.recv().await; }
                Err(_) => std::future::pending().await,
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();
        let exit = tokio::select! {
            _ = terminate => 0,
            _ = async {
                // A scheduled Windows process may have no console. Losing
                // that signal source is unrelated to a requested shutdown.
                if tokio::signal::ctrl_c().await.is_err() {
                    std::future::pending::<()>().await;
                }
            } => 0,
            _ = device_cli::yielded() => 0,
            _ = server_updater::restart_requested() => 0,
            _ = crate::desktop_core::deferred_restart_requested() => 0,
        };
        crate::imc::stop_sidecar().await;
        exit
    }));
    // Drop local tasks (including SleepGuard) before draining and optional exec.
    drop(local);
    // Stop advertising local control and sync endpoints as soon as the event
    // loop exits so a launching desktop does not attach to a shutting-down
    // service while the SDK drains.
    device_cli::stop_headless();
    crate::sync::remove_core_file();
    hub::quitting();
    db::flush();
    remote::stop_hosting();
    agl_bridge::shutdown();
    drop(_pid_guard);
    drop(_lock);
    if server_updater::is_restarting() {
        #[cfg(unix)]
        server_updater::exec_self();
        #[cfg(windows)]
        server_updater::finish_windows_restart();
    } else if crate::desktop_core::is_deferred_restarting() {
        exec_deferred_restart(crate::desktop_core::take_deferred_restart_exe());
    }
    code
}

#[cfg(unix)]
fn exec_deferred_restart(target: Option<PathBuf>) -> ! {
    use std::os::unix::process::CommandExt as _;
    let exe = target
        .filter(|p| p.is_absolute() && p.is_file())
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.canonicalize().ok().or(Some(p)))
        })
        .unwrap_or_else(|| PathBuf::from("codeany"));
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let err = std::process::Command::new(&exe).args(&args).exec();
    eprintln!("codeany: failed to restart into {}: {err}", exe.display());
    // Non-zero exit lets launchd/systemd restart the service cleanly.
    std::process::exit(75);
}

#[cfg(windows)]
fn exec_deferred_restart(target: Option<PathBuf>) {
    let exe = target
        .filter(|p| p.is_absolute() && p.is_file())
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("codeany"));
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Err(err) = crate::command(&exe).args(&args).spawn() {
        eprintln!("codeany: failed to restart into {}: {err}", exe.display());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::raise_nofile_limit;

    #[test]
    fn raise_nofile_limit_keeps_or_raises_soft_limit() {
        let mut before = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) }, 0);
        raise_nofile_limit();
        let mut after = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut after) }, 0);
        assert!(after.rlim_cur >= before.rlim_cur);
    }
}
