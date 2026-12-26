#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, Ordering};

pub mod agl_bridge;
pub mod automation;
pub mod bot_avatars;
pub mod bots;
pub mod briefing;
pub mod browser_bridge;
pub mod browser_host;
pub mod browser_use;
pub mod chat_tabs;
pub mod cli_install;
pub mod computer_use;
pub mod connany;
pub mod db;
pub mod desktop_core;
pub mod desktop_devices;
pub mod device_cli;
pub mod exec;
pub mod fastclaw;
pub mod fs_ops;
pub mod git;
pub mod grok_bot;
pub mod hub;
pub mod i18n;
pub mod ids;
pub mod im_bridge;
pub mod imc;
pub mod live;
pub mod mcp_launch;
pub mod mermaid;
pub mod paths;
pub mod peer;
pub mod power;
pub mod project_logo;
pub mod pty_host;
pub mod remote;
pub mod remote_workspace;
pub mod rt;
pub mod script_connect;
pub mod serve;
pub mod server_updater;
pub mod service;
pub mod ssh;
pub mod ssh_migration;
pub mod sync;
pub mod tasks;
pub mod terminal_model;
pub mod themes;
pub mod thread_map;
pub mod threads;
pub mod turn_cards;
pub mod ui_cards;
pub mod usage;

static SERVER_MODE: AtomicBool = AtomicBool::new(false);

/// Configure whether this binary was built without a desktop GUI (`codeany`
/// standalone headless server vs desktop app).
pub fn set_server_mode(server: bool) {
    SERVER_MODE.store(server, Ordering::Release);
}

pub fn is_server_mode() -> bool {
    SERVER_MODE.load(Ordering::Acquire)
}

/// Materialize the built-in `codeany` skill under `~/.codeany/skills/codeany/`
/// and synchronize minimal automation MCP entries (`codeany_automation`) for
/// detected local agents.
pub fn sync_builtin_skills() {
    let dir = paths::home().join("skills").join(codeany_skills::SKILL_NAME);
    if let Err(err) = codeany_skills::sync_to(&dir) {
        eprintln!("codeany: sync builtin skills: {err:#}");
    }
    mcp_launch::sync_automation_mcp_configs();
}

/// A command to run out of sight. Windows opens a console window for every
/// console program a GUI app starts, unless told not to.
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
