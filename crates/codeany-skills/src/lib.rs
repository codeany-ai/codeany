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
    /// Standard cross-agent directory (`~/.agents/skills`) plus every
    /// detected agent config directory already present on this machine.
    Auto,
    Agents,
    Claude,
    Codex,
    Gemini,
    Cursor,
    Opencode,
    Kiro,
    All,
}

/// Optional user overrides for agent config homes (e.g. `CLAUDE_CONFIG_DIR`,
/// `CODEX_HOME`). When `None`, standard defaults under `user_home` are used.
#[derive(Debug, Default, Clone)]
pub struct AgentHomeOverrides {
    pub claude_dir: Option<PathBuf>,
    pub codex_dir: Option<PathBuf>,
    pub kiro_dir: Option<PathBuf>,
}

impl AgentHomeOverrides {
    pub fn from_env() -> Self {
        let env_path = |key: &str| {
            std::env::var_os(key)
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
        };
        Self {
            claude_dir: env_path("CLAUDE_CONFIG_DIR"),
            codex_dir: env_path("CODEX_HOME"),
            kiro_dir: env_path("KIRO_HOME"),
        }
    }

    fn claude_root(&self, user_home: &Path) -> PathBuf {
        self.claude_dir
            .clone()
            .unwrap_or_else(|| user_home.join(".claude"))
    }

    fn codex_root(&self, user_home: &Path) -> PathBuf {
        self.codex_dir
            .clone()
            .unwrap_or_else(|| user_home.join(".codex"))
    }

    fn kiro_root(&self, user_home: &Path) -> PathBuf {
        self.kiro_dir
            .clone()
            .unwrap_or_else(|| user_home.join(".kiro"))
    }
}

impl LinkTarget {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "agents" => Some(Self::Agents),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "gemini" | "antigravity" => Some(Self::Gemini),
            "cursor" => Some(Self::Cursor),
            "opencode" => Some(Self::Opencode),
            "kiro" => Some(Self::Kiro),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    fn dirs(self, user_home: &Path, overrides: &AgentHomeOverrides) -> Vec<PathBuf> {
        let raw = match self {
            Self::Auto => {
                let mut dirs = vec![user_home.join(".agents/skills")];
                for root in [
                    overrides.claude_root(user_home),
                    overrides.codex_root(user_home),
                    user_home.join(".gemini"),
                    user_home.join(".cursor"),
                    user_home.join(".config/opencode"),
                    overrides.kiro_root(user_home),
                ] {
                    if root.is_dir() {
                        dirs.push(root.join("skills"));
                    }
                }
                dirs
            }
            Self::Agents => vec![user_home.join(".agents/skills")],
            Self::Claude => vec![overrides.claude_root(user_home).join("skills")],
            Self::Codex => vec![overrides.codex_root(user_home).join("skills")],
            Self::Gemini => vec![user_home.join(".gemini/skills")],
            Self::Cursor => vec![user_home.join(".cursor/skills")],
            Self::Opencode => vec![user_home.join(".config/opencode/skills")],
            Self::Kiro => vec![overrides.kiro_root(user_home).join("skills")],
            Self::All => known_skill_dirs(user_home, overrides),
        };
        dedup_paths(raw)
    }
}

/// All standard and agent-specific skill parent directories CodeAny knows about.
pub fn known_skill_dirs(user_home: &Path, overrides: &AgentHomeOverrides) -> Vec<PathBuf> {
    dedup_paths(vec![
        user_home.join(".agents/skills"),
        overrides.claude_root(user_home).join("skills"),
        overrides.codex_root(user_home).join("skills"),
        user_home.join(".gemini/skills"),
        user_home.join(".cursor/skills"),
        user_home.join(".config/opencode/skills"),
        overrides.kiro_root(user_home).join("skills"),
    ])
}

fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(paths.len());
    for p in paths {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Whether `dir` looks like a CodeAny-managed skill directory (contains a
/// `SKILL.md` with `name: codeany`), so we never clobber an unrelated user skill.
fn is_codeany_skill_dir(dir: &Path) -> bool {
    let Ok(content) = std::fs::read_to_string(dir.join("SKILL.md")) else {
        return false;
    };
    content.lines().take(8).any(|line| line.trim() == "name: codeany")
}

/// Symlink (or copy on Windows) `source_skill_dir` (`~/.codeany/skills/codeany`)
/// into external agent skill directories so upgrades automatically stay fresh.
pub fn link_to(source_skill_dir: &Path, user_home: &Path, target: LinkTarget) -> Result<Vec<PathBuf>> {
    link_to_with_overrides(source_skill_dir, user_home, target, &AgentHomeOverrides::from_env())
}

/// Like [`link_to`], with explicit agent home overrides (useful when the
/// current process runs with isolated agent env vars or in tests).
pub fn link_to_with_overrides(
    source_skill_dir: &Path,
    user_home: &Path,
    target: LinkTarget,
    overrides: &AgentHomeOverrides,
) -> Result<Vec<PathBuf>> {
    sync_to(source_skill_dir)?;
    let mut linked = Vec::new();
    for parent in target.dirs(user_home, overrides) {
        if std::fs::create_dir_all(&parent).is_err() {
            continue;
        }
        let dst = parent.join(SKILL_NAME);
        #[cfg(unix)]
        {
            if std::fs::read_link(&dst).ok().as_deref() == Some(source_skill_dir) {
                linked.push(dst);
                continue;
            }
            if let Ok(meta) = std::fs::symlink_metadata(&dst) {
                if meta.file_type().is_symlink() {
                    std::fs::remove_file(&dst)?;
                } else if meta.is_dir() && is_codeany_skill_dir(&dst) {
                    std::fs::remove_dir_all(&dst)?;
                } else if target == LinkTarget::Auto {
                    // Never clobber an unrelated user-owned file or skill folder during auto-sync.
                    continue;
                } else if meta.is_file() {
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
            if dst.exists() && !is_codeany_skill_dir(&dst) && target == LinkTarget::Auto {
                continue;
            }
            sync_to(&dst)?;
        }
        linked.push(dst);
    }
    Ok(linked)
}

/// Remove CodeAny-managed skill links from external agent skill directories.
pub fn unlink_from(
    source_skill_dir: &Path,
    user_home: &Path,
    target: LinkTarget,
    overrides: &AgentHomeOverrides,
) -> Result<Vec<PathBuf>> {
    let parents = match target {
        LinkTarget::Auto | LinkTarget::All => known_skill_dirs(user_home, overrides),
        other => other.dirs(user_home, overrides),
    };
    let mut removed = Vec::new();
    for parent in parents {
        let dst = parent.join(SKILL_NAME);
        let Ok(meta) = std::fs::symlink_metadata(&dst) else {
            continue;
        };
        #[cfg(unix)]
        {
            if meta.file_type().is_symlink() {
                let target_path = std::fs::read_link(&dst).ok();
                let owned = target_path.as_deref() == Some(source_skill_dir)
                    || target_path
                        .as_ref()
                        .is_some_and(|p| p.ends_with("skills/codeany"));
                if owned {
                    std::fs::remove_file(&dst)?;
                    removed.push(dst);
                }
            } else if meta.is_dir() && is_codeany_skill_dir(&dst) {
                std::fs::remove_dir_all(&dst)?;
                removed.push(dst);
            }
        }
        #[cfg(not(unix))]
        {
            if meta.is_dir() && is_codeany_skill_dir(&dst) {
                std::fs::remove_dir_all(&dst)?;
                removed.push(dst);
            }
        }
    }
    Ok(removed)
}

/// Return every external agent skill path currently linked (or synced) to
/// `source_skill_dir`.
pub fn linked_dirs(
    source_skill_dir: &Path,
    user_home: &Path,
    overrides: &AgentHomeOverrides,
) -> Vec<PathBuf> {
    let mut active = Vec::new();
    for parent in known_skill_dirs(user_home, overrides) {
        let dst = parent.join(SKILL_NAME);
        let Ok(meta) = std::fs::symlink_metadata(&dst) else {
            continue;
        };
        #[cfg(unix)]
        {
            if meta.file_type().is_symlink()
                && std::fs::read_link(&dst).ok().as_deref() == Some(source_skill_dir)
            {
                active.push(dst);
            } else if meta.is_dir() && is_codeany_skill_dir(&dst) {
                active.push(dst);
            }
        }
        #[cfg(not(unix))]
        {
            if meta.is_dir() && is_codeany_skill_dir(&dst) {
                active.push(dst);
            }
        }
    }
    active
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

    #[test]
    fn auto_link_only_targets_standard_and_existing_agent_dirs() {
        let root = std::env::temp_dir().join(format!("codeany-skills-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let source = home.join(".codeany/skills/codeany");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        // `.codex`, `.cursor`, `.kiro`, `.config/opencode` do NOT exist.

        let overrides = AgentHomeOverrides::default();
        let linked = link_to_with_overrides(&source, &home, LinkTarget::Auto, &overrides).unwrap();

        assert!(linked.contains(&home.join(".agents/skills/codeany")));
        assert!(linked.contains(&home.join(".claude/skills/codeany")));
        assert!(linked.contains(&home.join(".gemini/skills/codeany")));
        assert!(!home.join(".codex").exists());
        assert!(!home.join(".cursor").exists());
        assert!(!home.join(".kiro").exists());
        assert!(!home.join(".config/opencode").exists());

        let active = linked_dirs(&source, &home, &overrides);
        assert_eq!(active.len(), 3);

        let removed = unlink_from(&source, &home, LinkTarget::Auto, &overrides).unwrap();
        assert_eq!(removed.len(), 3);
        assert!(linked_dirs(&source, &home, &overrides).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_link_does_not_clobber_unrelated_skill_dir() {
        let root = std::env::temp_dir().join(format!("codeany-skills-preserve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let source = home.join(".codeany/skills/codeany");
        let custom = home.join(".agents/skills/codeany");
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::write(custom.join("SKILL.md"), "---\nname: custom-user-skill\n---\n").unwrap();

        let overrides = AgentHomeOverrides::default();
        let linked = link_to_with_overrides(&source, &home, LinkTarget::Auto, &overrides).unwrap();
        assert!(!linked.contains(&custom));
        assert!(std::fs::read_to_string(custom.join("SKILL.md")).unwrap().contains("custom-user-skill"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
