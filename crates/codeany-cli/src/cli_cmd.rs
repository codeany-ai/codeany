//! `codeany cli`: register, remove, or inspect the global `codeany` CLI binary.

use anyhow::{Result, bail};
use codeany_core::cli_install;
use serde_json::json;

pub fn is_command(arg: &str) -> bool {
    arg == "cli"
}

pub const USAGE: &str = "usage:
  codeany cli status [--json]      show global CLI registration and PATH status
  codeany cli install [--json]     register this `codeany` binary on PATH
  codeany cli uninstall [--json]   remove CodeAny-managed PATH links and disable auto-registration";

pub fn run(args: &[String]) -> i32 {
    match run_cli(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

fn run_cli(args: &[String]) -> Result<()> {
    let sub = args.get(1).map(String::as_str).unwrap_or("status");
    let rest = if args.len() > 2 { &args[2..] } else { &[] };
    let want_json = rest.iter().any(|a| a == "--json");
    match sub {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "status" => {
            let st = cli_install::status();
            if want_json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                print_status(&st);
            }
            Ok(())
        }
        "install" => {
            let st = cli_install::install()?;
            if want_json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                for p in &st.installed {
                    println!("Installed CLI at {}", p.display());
                }
                if !st.in_path {
                    println!("Note: add `~/.local/bin` to your shell PATH if `codeany` is not found in new shells.");
                }
            }
            Ok(())
        }
        "uninstall" => {
            let removed = cli_install::uninstall()?;
            if want_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "removed": removed,
                        "auto_disabled": true,
                    }))?
                );
            } else if removed.is_empty() {
                println!("No CodeAny-managed CLI links found (auto-registration disabled).");
            } else {
                for p in removed {
                    println!("Removed CLI link {}", p.display());
                }
            }
            Ok(())
        }
        other => bail!("unknown cli subcommand `{other}`\n\n{USAGE}"),
    }
}

fn print_status(st: &cli_install::CliStatus) {
    println!(
        "executable: {}",
        st.executable
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "unknown".into())
    );
    println!("in_path:    {}", if st.in_path { "yes" } else { "no" });
    println!(
        "auto_sync:  {}",
        if st.auto_disabled { "disabled" } else { "enabled" }
    );
    if st.installed.is_empty() {
        println!("installed:  none (run `codeany cli install`)");
    } else {
        for p in &st.installed {
            println!("installed:  {}", p.display());
        }
    }
}
