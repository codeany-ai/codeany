//! `codeany serve`: CodeAny without a window, for a server or a machine in
//! a closet. The same engine the app runs ([`crate::hub::Engine`]) keeps
//! this machine's workspaces and threads, runs their agents and scheduled
//! tasks, and serves them to the user's other devices and to the command
//! here (`codeany threads|run|…`).

use std::rc::Rc;

use crate::{agl_bridge, db, device_cli, hub, i18n, paths, peer, remote, rt};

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
            "CodeAny already runs on {} (the app, or `codeany serve`); it serves this machine",
            paths::home().display()
        )),
        Err(std::fs::TryLockError::Error(err)) => Err(format!("cannot lock {}: {err}", path.display())),
    }
}

/// Run until Ctrl-C; the exit code.
pub fn run() -> i32 {
    let _lock = match lock() {
        Ok(lock) => lock,
        Err(err) => {
            eprintln!("codeany: {err}");
            return 1;
        }
    };
    agl_bridge::set_home();
    i18n::apply(i18n::preference_from_setting(
        db::Db::open(&paths::database()).ok().and_then(|db| db.setting::<Option<String>>("language")).flatten(),
    ));
    agl_bridge::start_local();
    remote::init();
    let shared = remote::account().is_some() || !peer::peers().is_empty();
    if shared {
        if let Err(err) = remote::set_hosting(true) {
            eprintln!("codeany: {err:#}");
            return 1;
        }
        match remote::account() {
            Some((server, id)) => println!("codeany: serving this machine through {server} as {id}; Ctrl-C stops"),
            None => println!("codeany: serving this machine to paired devices; Ctrl-C stops"),
        }
    } else {
        println!(
            "codeany: serving this machine to commands here only (`codeany link <relay url> <pairing code>` shares it); Ctrl-C stops"
        );
    }

    let local = tokio::task::LocalSet::new();
    let code = agl_bridge::runtime().block_on(local.run_until(async move {
        let spawner: rt::Spawner = Rc::new(|future| {
            tokio::task::spawn_local(future);
        });
        let engine = hub::start(spawner, |_| {});
        device_cli::start_headless(engine.clone());
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break 0,
                _ = device_cli::yielded() => {
                    println!("codeany: the app runs here now; stopping");
                    break 0;
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {
                    if shared && let remote::HostStatus::Failed(message) = remote::host_status() {
                        eprintln!("codeany: {message}");
                        break 1;
                    }
                }
            }
        }
    }));
    hub::quitting();
    db::flush();
    remote::stop_hosting();
    agl_bridge::shutdown();
    code
}
