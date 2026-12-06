//! Where CodeAny keeps its data: `~/.codeany` for releases and
//! `~/.codeany-dev` for debug builds. `$CODEANY_HOME` overrides either.

use std::path::PathBuf;

pub const DEFAULT_SERVER_CDN: &str = "https://cdn.codeany.ai";

pub fn server_cdn() -> String {
    std::env::var("CODEANY_CDN")
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| DEFAULT_SERVER_CDN.into())
}

pub fn home() -> PathBuf {
    if let Some(dir) = std::env::var_os("CODEANY_HOME") {
        return PathBuf::from(dir);
    }
    let directory = if cfg!(debug_assertions) {
        ".codeany-dev"
    } else {
        ".codeany"
    };
    user_home().join(directory)
}

pub fn database() -> PathBuf {
    home().join("codeany.db")
}

pub fn images() -> PathBuf {
    home().join("images")
}

/// The working folder of a thread that has no project.
pub fn thread_dir(id: u64) -> PathBuf {
    home().join("threads").join(id.to_string())
}

/// Everything of bot `id`'s: its `profile` (who it is and what it
/// remembers, the part to export), its `transcripts` and its `workspace`.
pub fn bot_dir(id: &str) -> PathBuf {
    home().join("bots").join(id)
}

/// Who bot `id` is: `IDENTITY.md`, `SOUL.md` and `MEMORY.md`.
pub fn bot_profile_dir(id: &str) -> PathBuf {
    bot_dir(id).join("profile")
}

/// Everything of group `id`'s: its `profile` (who is in it, its rules and
/// what it remembers) and its `workspace`.
pub fn group_dir(id: &str) -> PathBuf {
    home().join("groups").join(id)
}

/// Who group `id` is: `IDENTITY.md`, `RULES.md` and `MEMORY.md`.
pub fn group_profile_dir(id: &str) -> PathBuf {
    group_dir(id).join("profile")
}

/// Where worktrees are checked out: `<worktree id>/<repository's folder>`,
/// one folder for each repository a worktree takes in.
pub fn worktrees() -> PathBuf {
    home().join("worktrees")
}

/// Where worktree `worktree` checks out `repo`.
pub fn worktree_checkout(worktree: &str, repo: &std::path::Path) -> PathBuf {
    worktrees().join(worktree).join(repo_folder(repo))
}

/// Where a thread's worktree of `repo` was checked out before worktrees
/// had ids, by the id of the thread that made it: those stay there.
pub fn worktree_dir(repo: &std::path::Path, id: u64) -> PathBuf {
    worktrees().join(repo_folder(repo)).join(id.to_string())
}

/// A repository's folder name, as worktrees are filed by.
fn repo_folder(repo: &std::path::Path) -> String {
    repo.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "repo".into())
}

/// The agent engine's state: its sessions, history and config.
pub fn agent_home() -> PathBuf {
    home().join("agent")
}

/// Built-in materialized skills directory (`~/.codeany/skills/`).
pub fn skills_dir() -> PathBuf {
    home().join("skills")
}

/// Temporary directory for CLI browser/computer screenshots (`~/.codeany/tmp/shots/`).
pub fn shots_dir() -> PathBuf {
    home().join("tmp").join("shots")
}

pub fn user_home() -> PathBuf {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).unwrap_or_default()
}
