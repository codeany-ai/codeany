//! Built-in CodeAny skills bundled directly into the `codeany-core` binary.
//!
//! `codeany-core` materializes these files into `~/.codeany/skills/codeany/`
//! at startup so internal sessions always have up-to-date guidance with zero
//! separate installation. External agents (e.g. in Termany, Claude Code,
//! Codex) can either call `codeany skills show [topic]` or run
//! `codeany skills link` to symlink their standard skills directory to
//! `~/.codeany/skills/codeany/`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

pub const SKILL_NAME: &str = "codeany";
pub const SKILL_MD: &str = include_str!("../../../skills/codeany/SKILL.md");
pub const REF_DEVICES_SSH: &str = include_str!("../../../skills/codeany/references/devices-ssh.md");
pub const REF_THREADS_PROJECTS: &str = include_str!("../../../skills/codeany/references/threads-projects.md");
pub const REF_BOTS_GROUPS: &str = include_str!("../../../skills/codeany/references/bots-groups.md");
pub const REF_TASKS_CONNECTORS: &str = include_str!("../../../skills/codeany/references/tasks-connectors.md");
pub const REF_TERMINAL_FS: &str = include_str!("../../../skills/codeany/references/terminal-fs.md");
pub const REF_BROWSER_COMPUTER: &str = include_str!("../../../skills/codeany/references/browser-computer.md");

pub struct SkillFile {
    pub rel_path: &'static str,
    pub topic: Option<&'static str>,
    pub content: &'static str,
}

pub const FILES: &[SkillFile] = &[
    SkillFile { rel_path: "SKILL.md", topic: None, content: SKILL_MD },
    SkillFile { rel_path: "references/devices-ssh.md", topic: Some("devices-ssh"), content: REF_DEVICES_SSH },
    SkillFile { rel_path: "references/threads-projects.md", topic: Some("threads-projects"), content: REF_THREADS_PROJECTS },
    SkillFile { rel_path: "references/bots-groups.md", topic: Some("bots-groups"), content: REF_BOTS_GROUPS },
    SkillFile { rel_path: "references/tasks-connectors.md", topic: Some("tasks-connectors"), content: REF_TASKS_CONNECTORS },
    SkillFile { rel_path: "references/terminal-fs.md", topic: Some("terminal-fs"), content: REF_TERMINAL_FS },
    SkillFile { rel_path: "references/browser-computer.md", topic: Some("browser-computer"), content: REF_BROWSER_COMPUTER },
];

/// Return the main `SKILL.md` (when `topic` is `None`) or a specific reference
/// document by topic slug (e.g. `devices-ssh`, `browser-computer`).
pub fn show(topic: Option<&str>) -> Option<&'static str> {
    let Some(topic) = topic.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(SKILL_MD);
    };
    let lower = topic.to_ascii_lowercase();
    let slug = lower.strip_suffix(".md").unwrap_or(&lower);
    FILES
        .iter()
        .find(|f| {
            f.topic == Some(slug)
                || f.rel_path.eq_ignore_ascii_case(topic)
                || f.rel_path
                    .strip_prefix("references/")
                    .and_then(|s| s.strip_suffix(".md"))
                    .is_some_and(|s| s == slug)
        })
        .map(|f| f.content)
}

/// List available topic slugs for `codeany skills show <topic>`.
pub fn topics() -> Vec<&'static str> {
    FILES.iter().filter_map(|f| f.topic).collect()
}

/// Materialize all bundled skill files under `dest_dir` (typically
/// `~/.codeany/skills/codeany`), updating only when file content differs.
pub fn sync_to(dest_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dest_dir)
        .with_context(|| format!("create skills directory {}", dest_dir.display()))?;
    for file in FILES {
        let target = dest_dir.join(file.rel_path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let same = std::fs::read_to_string(&target)
            .ok()
            .is_some_and(|existing| existing == file.content);
        if !same {
            std::fs::write(&target, file.content)
                .with_context(|| format!("write skill file {}", target.display()))?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkTarget {
    Agents,
    Claude,
    Codex,
    All,
}

impl LinkTarget {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "agents" => Some(Self::Agents),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    fn dirs(self, user_home: &Path) -> Vec<PathBuf> {
        match self {
            Self::Agents => vec![user_home.join(".agents/skills")],
            Self::Claude => vec![user_home.join(".claude/skills")],
            Self::Codex => vec![user_home.join(".codex/skills")],
            Self::All => vec![
                user_home.join(".agents/skills"),
                user_home.join(".claude/skills"),
                user_home.join(".codex/skills"),
            ],
        }
    }
}

/// Symlink (or copy on Windows) `source_skill_dir` (`~/.codeany/skills/codeany`)
/// into external agent skill directories so upgrades automatically stay fresh.
pub fn link_to(source_skill_dir: &Path, user_home: &Path, target: LinkTarget) -> Result<Vec<PathBuf>> {
    sync_to(source_skill_dir)?;
    let mut linked = Vec::new();
    for parent in target.dirs(user_home) {
        std::fs::create_dir_all(&parent)?;
        let dst = parent.join(SKILL_NAME);
        #[cfg(unix)]
        {
            if std::fs::read_link(&dst).ok().as_deref() == Some(source_skill_dir) {
                linked.push(dst);
                continue;
            }
            if let Ok(meta) = std::fs::symlink_metadata(&dst) {
                if meta.file_type().is_symlink() || meta.is_file() {
                    std::fs::remove_file(&dst)?;
                } else if meta.is_dir() {
                    std::fs::remove_dir_all(&dst)?;
                }
            }
            std::os::unix::fs::symlink(source_skill_dir, &dst)
                .with_context(|| format!("symlink {} -> {}", dst.display(), source_skill_dir.display()))?;
        }
        #[cfg(not(unix))]
        {
            sync_to(&dst)?;
        }
        linked.push(dst);
    }
    Ok(linked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_show_and_topics_work() {
        let dir = std::env::temp_dir().join(format!("codeany-skills-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        sync_to(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("SKILL.md")).unwrap(), SKILL_MD);
        assert_eq!(
            std::fs::read_to_string(dir.join("references/browser-computer.md")).unwrap(),
            REF_BROWSER_COMPUTER
        );
        assert_eq!(show(None), Some(SKILL_MD));
        assert_eq!(show(Some("devices-ssh")), Some(REF_DEVICES_SSH));
        assert_eq!(show(Some("browser-computer.md")), Some(REF_BROWSER_COMPUTER));
        assert_eq!(topics().len(), 6);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
