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

/// Whether `path` uses Windows path syntax (drive letter like `C:\...`, UNC
/// `\\server\share`, or backslash separators), even when inspected on Unix.
pub fn is_windows_path(path: &std::path::Path) -> bool {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || s.starts_with(r"\\")
        || (!s.starts_with('/') && s.contains('\\'))
}

/// Whether `path` is absolute on either POSIX (`/foo`) or Windows (`C:\foo`, `C:/foo`, `\\server\share`),
/// even when evaluated on a different host OS.
pub fn is_any_absolute(path: &std::path::Path) -> bool {
    if path.is_absolute() {
        return true;
    }
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    s.starts_with(r"\\") || s.starts_with('/')
}

/// Join `child` onto a remote path `dir` while preserving Windows vs POSIX separators.
pub fn remote_join(dir: &std::path::Path, child: &str) -> PathBuf {
    if is_windows_path(dir) {
        let base = dir.to_string_lossy();
        let base = base.trim_end_matches(['\\', '/']);
        let child = child.trim_start_matches(['\\', '/']);
        if child.is_empty() {
            return dir.to_path_buf();
        }
        let normalized = child.replace('/', "\\");
        return PathBuf::from(format!("{base}\\{normalized}"));
    }
    dir.join(child)
}

/// Resolve `path` relative to `base` unless `path` is already absolute (POSIX or Windows).
pub fn remote_resolve(base: &std::path::Path, path: &std::path::Path) -> PathBuf {
    if is_any_absolute(path) {
        return path.to_path_buf();
    }
    remote_join(base, &path.to_string_lossy())
}

/// Parent directory of a remote path `path`, handling Windows drive/UNC roots
/// even when running on a Unix host.
pub fn remote_parent(path: &std::path::Path) -> Option<PathBuf> {
    if is_windows_path(path) {
        let s = path.to_string_lossy();
        let trimmed = s.trim_end_matches(['\\', '/']);
        let bytes = trimmed.as_bytes();
        // Drive root like `C:` / `C:\`.
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return None;
        }
        // UNC root like `\\server\share`.
        if let Some(unc_rest) = trimmed.strip_prefix(r"\\") {
            let sep_count = unc_rest.matches(['\\', '/']).count();
            if sep_count <= 1 {
                return None;
            }
        }
        let pos = trimmed.rfind(['\\', '/'])?;
        let prefix = &trimmed[..pos];
        if prefix.is_empty() {
            return None;
        }
        let pbytes = prefix.as_bytes();
        if pbytes.len() == 2 && pbytes[0].is_ascii_alphabetic() && pbytes[1] == b':' {
            return Some(PathBuf::from(format!("{prefix}\\")));
        }
        return Some(PathBuf::from(prefix));
    }
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(PathBuf::from)
}

/// Final path component of a local or remote path, handling Windows separators on Unix.
pub fn remote_file_name(path: &std::path::Path) -> Option<String> {
    if is_windows_path(path) {
        let s = path.to_string_lossy();
        let trimmed = s.trim_end_matches(['\\', '/']);
        let bytes = trimmed.as_bytes();
        if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return None;
        }
        let name = trimmed.rsplit(['\\', '/']).next().unwrap_or("");
        return (!name.is_empty()).then(|| name.to_string());
    }
    path.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// File extension of a local or remote path, handling Windows separators on Unix
/// (so `D:\code.v1\README` has no extension instead of `v1\README`).
pub fn remote_extension(path: &std::path::Path) -> Option<String> {
    let name = remote_file_name(path)?;
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty()).then(|| ext.to_string())
}

/// File stem (file name without its extension) for a local or remote path.
pub fn remote_file_stem(path: &std::path::Path) -> Option<String> {
    let name = remote_file_name(path)?;
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => Some(stem.to_string()),
        _ => Some(name),
    }
}

/// Strip `base` from `path`, handling Windows separators and case-insensitive
/// prefixes even when inspected on Unix.
pub fn remote_strip_prefix(path: &std::path::Path, base: &std::path::Path) -> Option<String> {
    if is_windows_path(path) || is_windows_path(base) {
        let p = path.to_string_lossy().replace('/', "\\");
        let b = base.to_string_lossy().replace('/', "\\");
        let p_trimmed = p.trim_end_matches('\\');
        let b_trimmed = b.trim_end_matches('\\');
        if p_trimmed.len() < b_trimmed.len() {
            return None;
        }
        if !p_trimmed.is_char_boundary(b_trimmed.len()) {
            return None;
        }
        let (head, tail) = p_trimmed.split_at(b_trimmed.len());
        if !head.eq_ignore_ascii_case(b_trimmed) {
            return None;
        }
        if tail.is_empty() {
            return Some(String::new());
        }
        let rest = tail.strip_prefix('\\')?;
        return Some(rest.to_string());
    }
    path.strip_prefix(base).ok().map(|p| p.display().to_string())
}

/// Whether two remote paths refer to the same file, normalizing Windows separators and ASCII case.
pub fn same_remote_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    if is_windows_path(a) || is_windows_path(b) {
        let na = a.to_string_lossy().replace('/', "\\");
        let nb = b.to_string_lossy().replace('/', "\\");
        return na.trim_end_matches('\\').eq_ignore_ascii_case(nb.trim_end_matches('\\'));
    }
    false
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn remote_path_helpers_handle_windows_and_posix_paths() {
        assert!(is_windows_path(Path::new(r"C:\Users\Administrator")));
        assert!(is_windows_path(Path::new(r"\\server\share\proj")));
        assert!(!is_windows_path(Path::new("/Users/idoubi/code")));

        assert_eq!(
            remote_join(Path::new(r"C:\Users\Administrator"), "code"),
            PathBuf::from(r"C:\Users\Administrator\code")
        );
        assert_eq!(
            remote_join(Path::new(r"C:\"), "Users"),
            PathBuf::from(r"C:\Users")
        );
        assert_eq!(
            remote_join(Path::new("/Users/idoubi"), "code"),
            PathBuf::from("/Users/idoubi/code")
        );

        assert_eq!(
            remote_parent(Path::new(r"C:\Users\Administrator")),
            Some(PathBuf::from(r"C:\Users"))
        );
        assert_eq!(
            remote_parent(Path::new(r"C:\Users")),
            Some(PathBuf::from(r"C:\"))
        );
        assert_eq!(remote_parent(Path::new(r"C:\")), None);
        assert_eq!(remote_parent(Path::new(r"\\server\share")), None);
        assert_eq!(
            remote_parent(Path::new(r"\\server\share\proj")),
            Some(PathBuf::from(r"\\server\share"))
        );
        assert_eq!(
            remote_parent(Path::new("/Users/idoubi")),
            Some(PathBuf::from("/Users"))
        );
        assert_eq!(remote_parent(Path::new("/")), None);

        assert_eq!(
            remote_file_name(Path::new(r"C:\Users\Administrator\my-app")),
            Some("my-app".into())
        );
        assert_eq!(remote_file_name(Path::new(r"C:\")), None);
        assert_eq!(
            remote_file_name(Path::new("/Users/idoubi/my-app")),
            Some("my-app".into())
        );

        assert!(is_any_absolute(Path::new(r"D:\code\demo\index.html")));
        assert!(is_any_absolute(Path::new("D:/code/demo/index.html")));
        assert!(is_any_absolute(Path::new(r"\\server\share\index.html")));
        assert!(is_any_absolute(Path::new("/Users/idoubi/index.html")));
        assert!(!is_any_absolute(Path::new(r"sub\index.html")));
        assert!(!is_any_absolute(Path::new("index.html")));

        assert_eq!(
            remote_resolve(Path::new(r"D:\code\demo"), Path::new(r"D:\code\demo\index.html")),
            PathBuf::from(r"D:\code\demo\index.html")
        );
        assert_eq!(
            remote_resolve(Path::new(r"D:\code\demo"), Path::new("sub/index.html")),
            PathBuf::from(r"D:\code\demo\sub\index.html")
        );

        assert_eq!(
            remote_extension(Path::new(r"D:\code\demo\index.html")),
            Some("html".into())
        );
        assert_eq!(remote_extension(Path::new(r"D:\code.v1\README")), None);
        assert_eq!(
            remote_file_stem(Path::new(r"D:\code\demo\index.html")),
            Some("index".into())
        );

        assert_eq!(
            remote_strip_prefix(Path::new(r"D:\code\demo\sub\index.html"), Path::new(r"d:\code\demo")),
            Some(r"sub\index.html".into())
        );
        assert_eq!(
            remote_strip_prefix(Path::new(r"D:\code\demo"), Path::new(r"D:\code\demo")),
            Some(String::new())
        );
        assert!(same_remote_path(
            Path::new(r"D:\code\demo\index.html"),
            Path::new("d:/code/demo/index.html")
        ));
    }
}
