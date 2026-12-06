//! `codeany skills`: inspect, synchronize, or link the built-in CodeAny skill.

use anyhow::{Result, bail};
use codeany_core::{agl_bridge, cli_install, paths};
use codeany_skills::{LinkTarget, SKILL_NAME};
use serde_json::json;

pub fn is_command(arg: &str) -> bool {
    matches!(arg, "skills" | "skill")
}

pub const USAGE: &str = "usage:
  codeany skills list [--json]                     list built-in skill topics and linked agent dirs
  codeany skills show [topic]                      print SKILL.md or a topic reference
  codeany skills sync [--json]                     sync built-in skills into ~/.codeany/skills/codeany
  codeany skills link [--target auto|agents|claude|codex|gemini|cursor|opencode|kiro|all] [--json]
                                                   symlink external agent skill dirs to ~/.codeany/skills/codeany
  codeany skills unlink [--target auto|agents|claude|codex|gemini|cursor|opencode|kiro|all] [--json]
                                                   remove CodeAny skill links from external agent dirs";

pub fn run(args: &[String]) -> i32 {
    match cli(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

fn parse_target(rest: &[String]) -> Result<LinkTarget> {
    let mut target = LinkTarget::Auto;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        if arg == "--target" {
            let val = it.next().ok_or_else(|| anyhow::anyhow!("--target needs a value"))?;
            target = LinkTarget::parse(val).ok_or_else(|| {
                anyhow::anyhow!(
                    "invalid target `{val}` (expected auto|agents|claude|codex|gemini|cursor|opencode|kiro|all)"
                )
            })?;
        }
    }
    Ok(target)
}

fn cli(args: &[String]) -> Result<()> {
    let sub = args.get(1).map(String::as_str).unwrap_or("show");
    let rest = if args.len() > 2 { &args[2..] } else { &[] };
    let want_json = rest.iter().any(|a| a == "--json");
    let dir = paths::home().join("skills").join(SKILL_NAME);
    let user_home = paths::user_home();
    let overrides = agl_bridge::user_skill_home_overrides();
    match sub {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "list" | "ls" => {
            let topics = codeany_skills::topics();
            let linked = codeany_skills::linked_dirs(&dir, &user_home, &overrides);
            let auto_disabled = cli_install::is_skills_auto_disabled();
            if want_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "name": SKILL_NAME,
                        "dir": dir,
                        "topics": topics,
                        "linked": linked,
                        "auto_disabled": auto_disabled,
                    }))?
                );
            } else {
                println!("{SKILL_NAME} ({})", dir.display());
                for t in topics {
                    println!("  {t}");
                }
                if !linked.is_empty() {
                    println!("linked:");
                    for p in linked {
                        println!("  {}", p.display());
                    }
                }
            }
            Ok(())
        }
        "show" => {
            let topic = rest.iter().find(|a| !a.starts_with('-')).map(String::as_str);
            let Some(text) = codeany_skills::show(topic) else {
                bail!(
                    "unknown skill topic `{}` (available: {})",
                    topic.unwrap_or_default(),
                    codeany_skills::topics().join(", ")
                );
            };
            print!("{text}");
            if !text.ends_with('\n') {
                println!();
            }
            Ok(())
        }
        "sync" => {
            codeany_skills::sync_to(&dir)?;
            if want_json {
                println!("{}", serde_json::to_string_pretty(&json!({ "dir": dir, "synced": true }))?);
            } else {
                println!("Synced built-in skills to {}", dir.display());
            }
            Ok(())
        }
        "link" => {
            let target = parse_target(rest)?;
            cli_install::set_skills_auto_disabled(false)?;
            let linked = codeany_skills::link_to_with_overrides(&dir, &user_home, target, &overrides)?;
            if want_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "source": dir,
                        "linked": linked,
                    }))?
                );
            } else {
                for p in linked {
                    println!("Linked {} -> {}", p.display(), dir.display());
                }
            }
            Ok(())
        }
        "unlink" => {
            let target = parse_target(rest)?;
            if matches!(target, LinkTarget::Auto | LinkTarget::All) {
                cli_install::set_skills_auto_disabled(true)?;
            }
            let removed = codeany_skills::unlink_from(&dir, &user_home, target, &overrides)?;
            if want_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "source": dir,
                        "removed": removed,
                        "auto_disabled": cli_install::is_skills_auto_disabled(),
                    }))?
                );
            } else if removed.is_empty() {
                println!("No CodeAny skill links found.");
            } else {
                for p in removed {
                    println!("Unlinked {}", p.display());
                }
            }
            Ok(())
        }
        other => bail!("unknown skills subcommand `{other}`\n\n{USAGE}"),
    }
}
