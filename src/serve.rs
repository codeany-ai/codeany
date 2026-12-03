//! `codeany serve`: CodeAny without a window, for a server or a machine in
//! a closet. The same engine the app runs ([`crate::hub::Engine`]) keeps
//! this machine's workspaces and threads, runs their agents and scheduled
//! tasks, and serves them to the user's other devices and to the command
//! here (`codeany threads|run|…`).

use std::rc::Rc;

use crate::{agl_bridge, db, device_cli, hub, i18n, paths, remote, rt, server_updater};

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

/// Run until Ctrl-C; the exit code.
pub fn run() -> i32 {
    raise_nofile_limit();
    let _lock = match lock() {
        Ok(lock) => lock,
        Err(err) => {
            eprintln!("codeany: {err}");
            return 1;
        }
    };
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

    let local = tokio::task::LocalSet::new();
    let code = agl_bridge::runtime().block_on(local.run_until(async move {
        let spawner: rt::Spawner = Rc::new(|future| {
            tokio::task::spawn_local(future);
        });
        let engine = hub::start(spawner, crate::desktop_core::changed);
        crate::desktop_core::start(&engine);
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
        tokio::select! {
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
        }
    }));
    hub::quitting();
    db::flush();
    remote::stop_hosting();
    agl_bridge::shutdown();
    crate::sync::remove_core_file();
    device_cli::stop_headless();
    drop(_lock);
    if server_updater::is_restarting() {
        #[cfg(unix)]
        server_updater::exec_self();
        #[cfg(windows)]
        server_updater::finish_windows_restart();
    }
    code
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
