//! `codeany skills`: inspect, synchronize, or link the built-in CodeAny skill.

use anyhow::{Result, bail};
use codeany_core::paths;
use codeany_skills::{LinkTarget, SKILL_NAME};
use serde_json::json;

pub fn is_command(arg: &str) -> bool {
    matches!(arg, "skills" | "skill")
}

pub const USAGE: &str = "usage:
  codeany skills list [--json]                     list built-in skill topics
  codeany skills show [topic]                      print SKILL.md or a topic reference
  codeany skills sync [--json]                     sync built-in skills into ~/.codeany/skills/codeany
  codeany skills link [--target agents|claude|codex|all] [--json]
                                                   symlink external agent skill dirs to ~/.codeany/skills/codeany";

pub fn run(args: &[String]) -> i32 {
    match cli(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

fn cli(args: &[String]) -> Result<()> {
    let sub = args.get(1).map(String::as_str).unwrap_or("show");
    let rest = if args.len() > 2 { &args[2..] } else { &[] };
    let want_json = rest.iter().any(|a| a == "--json");
    let dir = paths::home().join("skills").join(SKILL_NAME);
    match sub {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "list" | "ls" => {
            let topics = codeany_skills::topics();
            if want_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "name": SKILL_NAME,
                        "dir": dir,
                        "topics": topics,
                    }))?
                );
            } else {
                println!("{SKILL_NAME} ({})", dir.display());
                for t in topics {
                    println!("  {t}");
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
            let mut target = LinkTarget::Agents;
            let mut it = rest.iter();
            while let Some(arg) = it.next() {
                if arg == "--target" {
                    let val = it.next().ok_or_else(|| anyhow::anyhow!("--target needs a value"))?;
                    target = LinkTarget::parse(val)
                        .ok_or_else(|| anyhow::anyhow!("invalid target `{val}` (expected agents|claude|codex|all)"))?;
                }
            }
            let linked = codeany_skills::link_to(&dir, &paths::user_home(), target)?;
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
        other => bail!("unknown skills subcommand `{other}`\n\n{USAGE}"),
    }
}
