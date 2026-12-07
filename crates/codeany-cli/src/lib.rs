//! CodeAny CLI subcommands: works identically on headless servers and desktop builds.

pub mod agents_cli;
pub mod browser_cli;
pub mod cli_cmd;
pub mod computer_cli;
pub mod connector_cli;
pub mod fs_cli;
pub mod peer_cli;
pub mod peer_ops;
pub mod skills_cmd;
pub mod ssh_cli;
pub mod status_cli;
pub mod task_cli;
pub mod term_cli;
pub mod thread_cli;

pub use thread_cli::USAGE;

/// Dispatch CLI subcommands. Returns `Some(exit_code)` if `args` matched a CLI
/// command, or `None` when the caller should launch the desktop UI (or print
/// headless usage).
pub fn dispatch(args: &[String]) -> Option<i32> {
    let first = args.first().map(String::as_str)?;
    if matches!(first, "--version" | "-V") {
        println!("codeany {}", env!("CARGO_PKG_VERSION"));
        return Some(0);
    }
    if matches!(first, "help" | "--help" | "-h") {
        println!("codeany {}\n\n{}", env!("CARGO_PKG_VERSION"), USAGE);
        return Some(0);
    }
    if codeany_core::device_cli::is_command(first) {
        return Some(codeany_core::device_cli::run_cli(args));
    }
    if status_cli::is_command(first) {
        return Some(status_cli::run(args));
    }
    if ssh_cli::is_command(first) {
        return Some(ssh_cli::run(args));
    }
    if agents_cli::is_command(first) {
        return Some(agents_cli::run(args));
    }
    if fs_cli::is_command(first) {
        return Some(fs_cli::run(args));
    }
    if browser_cli::is_command(first) {
        return Some(browser_cli::run(args));
    }
    if computer_cli::is_command(first) {
        return Some(computer_cli::run(args));
    }
    if thread_cli::is_command(first) {
        return Some(thread_cli::run(args));
    }
    if task_cli::is_command(first) {
        return Some(task_cli::run(args));
    }
    if term_cli::is_command(first) {
        return Some(term_cli::run(args));
    }
    if connector_cli::is_command(first) {
        return Some(connector_cli::run(args));
    }
    if peer_cli::is_command(first) {
        return Some(peer_cli::run(args));
    }
    if skills_cmd::is_command(first) {
        return Some(skills_cmd::run(args));
    }
    if cli_cmd::is_command(first) {
        return Some(cli_cmd::run(args));
    }
    if first == "service" {
        return Some(codeany_core::service::run(args));
    }
    if first == "serve" {
        return Some(codeany_core::serve::run());
    }
    if first == "pty-daemon" {
        return Some(codeany_core::pty_host::run_daemon());
    }
    if first == "link" {
        return Some(codeany_core::remote::serve_cli(args));
    }
    if first == "login" {
        return Some(codeany_core::remote::login_cli(args));
    }
    if first == "update" {
        return Some(codeany_core::server_updater::cli(args));
    }
    None
}
