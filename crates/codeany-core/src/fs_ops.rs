//! Local and cross-device filesystem operations (`fs.ls`, `fs.read`, `fs.write`,
//! `fs.edit`, `fs.stat`, `fs.search`, `fs.mkdir`, `fs.rm`) served by `codeany-core`
//! over the authenticated `sync` RPC channel.

use std::{
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Value, json};

const MAX_READ_BYTES: usize = 2 * 1024 * 1024;
const MAX_WRITE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SEARCH_MATCHES: usize = 200;
const MAX_SEARCH_FILES: usize = 4_000;

pub fn handles(method: &str) -> bool {
    matches!(
        method,
        "fs.ls" | "fs.read" | "fs.write" | "fs.edit" | "fs.stat" | "fs.search" | "fs.mkdir" | "fs.rm"
    )
}

pub fn serve(method: &str, params: Value) -> Result<Value> {
    match method {
        "fs.ls" => ls(params),
        "fs.read" => read(params),
        "fs.write" => write(params),
        "fs.edit" => edit(params),
        "fs.stat" => stat(params),
        "fs.search" => search(params),
        "fs.mkdir" => mkdir(params),
        "fs.rm" => rm(params),
        _ => bail!("unknown fs method `{method}`"),
    }
}

fn expand_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("path is required");
    }
    let expanded = if trimmed == "~" {
        crate::paths::user_home()
    } else if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        crate::paths::user_home().join(rest.trim_start_matches(['/', '\\']))
    } else {
        PathBuf::from(trimmed)
    };
    Ok(expanded)
}

fn req_path(params: &Value, key: &str) -> Result<PathBuf> {
    let raw = params[key]
        .as_str()
        .ok_or_else(|| anyhow!("{key} is required"))?;
    expand_path(raw)
}

fn mtime_ms(meta: &fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
}

fn ls(params: Value) -> Result<Value> {
    let path = match params["path"].as_str() {
        Some(p) if !p.trim().is_empty() => expand_path(p)?,
        _ => crate::paths::user_home(),
    };
    let show_hidden = params["all"].as_bool().unwrap_or(false);
    let mut entries = Vec::new();
    for entry in fs::read_dir(&path).with_context(|| format!("read directory {}", path.display()))? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let entry_path = entry.path();
        let sym_meta = fs::symlink_metadata(&entry_path).ok();
        let meta = fs::metadata(&entry_path).ok().or_else(|| sym_meta.clone());
        let kind = if sym_meta.as_ref().is_some_and(|m| m.file_type().is_symlink()) {
            if meta.as_ref().is_some_and(|m| m.is_dir()) {
                "symlink_dir"
            } else {
                "symlink"
            }
        } else if meta.as_ref().is_some_and(|m| m.is_dir()) {
            "dir"
        } else {
            "file"
        };
        entries.push(json!({
            "name": name,
            "path": entry_path,
            "kind": kind,
            "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
            "modified_ms": meta.as_ref().and_then(mtime_ms),
        }));
    }
    entries.sort_by(|a, b| {
        let a_dir = matches!(a["kind"].as_str(), Some("dir" | "symlink_dir"));
        let b_dir = matches!(b["kind"].as_str(), Some("dir" | "symlink_dir"));
        b_dir
            .cmp(&a_dir)
            .then_with(|| {
                a["name"]
                    .as_str()
                    .unwrap_or("")
                    .to_ascii_lowercase()
                    .cmp(&b["name"].as_str().unwrap_or("").to_ascii_lowercase())
            })
    });
    Ok(json!({
        "path": path,
        "entries": entries,
    }))
}

fn stat(params: Value) -> Result<Value> {
    let path = req_path(&params, "path")?;
    let sym = fs::symlink_metadata(&path);
    match sym {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({
            "path": path,
            "exists": false,
        })),
        Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
        Ok(sym_meta) => {
            let meta = fs::metadata(&path).unwrap_or(sym_meta.clone());
            let target = if sym_meta.file_type().is_symlink() {
                fs::read_link(&path).ok()
            } else {
                None
            };
            Ok(json!({
                "path": path,
                "exists": true,
                "is_dir": meta.is_dir(),
                "is_file": meta.is_file(),
                "is_symlink": sym_meta.file_type().is_symlink(),
                "symlink_target": target,
                "size": meta.len(),
                "readonly": meta.permissions().readonly(),
                "modified_ms": mtime_ms(&meta),
            }))
        }
    }
}

fn read(params: Value) -> Result<Value> {
    let path = req_path(&params, "path")?;
    let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    if bytes.len() > MAX_READ_BYTES {
        bail!(
            "{} is {} bytes (limit {} bytes)",
            path.display(),
            bytes.len(),
            MAX_READ_BYTES
        );
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow!("{} is not valid UTF-8 text (use `codeany fetch` for binary files)", path.display()))?;
    let total_lines = text.lines().count();
    let offset = params["offset"].as_u64().unwrap_or(1).max(1) as usize;
    let limit = params["limit"].as_u64().map(|n| n as usize);
    let content = if offset > 1 || limit.is_some() {
        let iter = text.lines().skip(offset - 1);
        let slice: Vec<&str> = match limit {
            Some(n) => iter.take(n).collect(),
            None => iter.collect(),
        };
        slice.join("\n")
    } else {
        text
    };
    Ok(json!({
        "path": path,
        "total_lines": total_lines,
        "offset": offset,
        "content": content,
    }))
}

fn write(params: Value) -> Result<Value> {
    let path = req_path(&params, "path")?;
    let content = params["content"]
        .as_str()
        .ok_or_else(|| anyhow!("content is required"))?;
    if content.len() > MAX_WRITE_BYTES {
        bail!("content exceeds {} byte limit", MAX_WRITE_BYTES);
    }
    let append = params["append"].as_bool().unwrap_or(false);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    if append {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().create(true).append(true).open(&path)?;
        f.write_all(content.as_bytes())?;
    } else {
        fs::write(&path, content.as_bytes())
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(json!({
        "path": path,
        "bytes": content.len(),
        "append": append,
    }))
}

fn edit(params: Value) -> Result<Value> {
    let path = req_path(&params, "path")?;
    let old = params["old"]
        .as_str()
        .ok_or_else(|| anyhow!("old is required"))?;
    let new = params["new"]
        .as_str()
        .ok_or_else(|| anyhow!("new is required"))?;
    let replace_all = params["all"].as_bool().unwrap_or(false);
    if old.is_empty() {
        bail!("old text must not be empty");
    }
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let count = text.matches(old).count();
    if count == 0 {
        bail!("old text not found in {}", path.display());
    }
    if !replace_all && count > 1 {
        bail!(
            "old text matched {count} times in {} (pass `all: true` or provide more context)",
            path.display()
        );
    }
    let updated = if replace_all {
        text.replace(old, new)
    } else {
        text.replacen(old, new, 1)
    };
    fs::write(&path, updated.as_bytes()).with_context(|| format!("write {}", path.display()))?;
    Ok(json!({
        "path": path,
        "replacements": if replace_all { count } else { 1 },
    }))
}

fn mkdir(params: Value) -> Result<Value> {
    let path = req_path(&params, "path")?;
    fs::create_dir_all(&path).with_context(|| format!("mkdir {}", path.display()))?;
    Ok(json!({ "path": path, "created": true }))
}

fn rm(params: Value) -> Result<Value> {
    let path = req_path(&params, "path")?;
    let recursive = params["recursive"].as_bool().unwrap_or(false);
    let canonical_home = fs::canonicalize(crate::paths::user_home()).ok();
    let canonical_target = fs::canonicalize(&path).ok();
    if path == Path::new("/") || (canonical_home.is_some() && canonical_target == canonical_home) {
        bail!("refusing to remove {}", path.display());
    }
    let meta = fs::symlink_metadata(&path).with_context(|| format!("stat {}", path.display()))?;
    if meta.is_dir() {
        if recursive {
            fs::remove_dir_all(&path).with_context(|| format!("remove {}", path.display()))?;
        } else {
            fs::remove_dir(&path).with_context(|| format!("remove {}", path.display()))?;
        }
    } else {
        fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    }
    Ok(json!({ "path": path, "removed": true }))
}

fn search(params: Value) -> Result<Value> {
    let root = match params["path"].as_str() {
        Some(p) if !p.trim().is_empty() => expand_path(p)?,
        _ => std::env::current_dir()?,
    };
    let pattern = params["pattern"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("pattern is required"))?;
    let regex_mode = params["regex"].as_bool().unwrap_or(false);
    let case_insensitive = params["ignore_case"].as_bool().unwrap_or(false);
    let max_results = params["limit"]
        .as_u64()
        .map(|n| (n as usize).clamp(1, MAX_SEARCH_MATCHES))
        .unwrap_or(50);

    let re = if regex_mode {
        let pat = if case_insensitive {
            format!("(?i){pattern}")
        } else {
            pattern.to_string()
        };
        Some(regex::Regex::new(&pat).context("invalid search regex")?)
    } else {
        None
    };
    let needle_lower = pattern.to_ascii_lowercase();

    let mut matches = Vec::new();
    let mut visited = 0usize;
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        if matches.len() >= max_results || visited >= MAX_SEARCH_FILES {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if matches.len() >= max_results || visited >= MAX_SEARCH_FILES {
                break;
            }
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if matches!(
                name_s.as_ref(),
                ".git" | "node_modules" | "target" | ".next" | "dist" | "__pycache__"
            ) {
                continue;
            }
            let p = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(p);
                continue;
            }
            if !meta.is_file() || meta.len() > 512 * 1024 {
                continue;
            }
            visited += 1;
            let Ok(text) = fs::read_to_string(&p) else { continue };
            for (idx, line) in text.lines().enumerate() {
                let hit = match &re {
                    Some(r) => r.is_match(line),
                    None if case_insensitive => line.to_ascii_lowercase().contains(&needle_lower),
                    None => line.contains(pattern),
                };
                if hit {
                    matches.push(json!({
                        "path": p,
                        "line": idx + 1,
                        "text": line.chars().take(300).collect::<String>(),
                    }));
                    if matches.len() >= max_results {
                        break;
                    }
                }
            }
        }
    }
    Ok(json!({
        "root": root,
        "pattern": pattern,
        "matches": matches,
        "truncated": matches.len() >= max_results || visited >= MAX_SEARCH_FILES,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fs_ops_roundtrip() {
        let dir = std::env::temp_dir().join(format!("codeany-fs-test-{}", uuid::Uuid::new_v4().simple()));
        let file = dir.join("sub/hello.txt");
        serve("fs.mkdir", json!({ "path": dir.join("sub") })).unwrap();
        serve("fs.write", json!({ "path": file, "content": "alpha\nbeta\ngamma\n" })).unwrap();
        let st = serve("fs.stat", json!({ "path": file })).unwrap();
        assert_eq!(st["exists"], true);
        assert_eq!(st["is_file"], true);

        let rd = serve("fs.read", json!({ "path": file, "offset": 2, "limit": 1 })).unwrap();
        assert_eq!(rd["content"], "beta");
        assert_eq!(rd["total_lines"], 3);

        serve("fs.edit", json!({ "path": file, "old": "beta", "new": "BETA" })).unwrap();
        let hits = serve("fs.search", json!({ "path": dir, "pattern": "BETA" })).unwrap();
        assert_eq!(hits["matches"].as_array().unwrap().len(), 1);
        assert_eq!(hits["matches"][0]["line"], 2);

        let listed = serve("fs.ls", json!({ "path": dir.join("sub") })).unwrap();
        assert_eq!(listed["entries"][0]["name"], "hello.txt");

        serve("fs.rm", json!({ "path": dir, "recursive": true })).unwrap();
        assert!(!dir.exists());
    }
}
