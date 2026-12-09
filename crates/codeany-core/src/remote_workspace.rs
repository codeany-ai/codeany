//! Cross-device workspace execution ("Split Execution"):
//! a thread's project files, git worktree, and development environment stay on
//! `project_machine`, while the coding agent runs on `agent_machine` (e.g. a
//! remote Windows/Linux machine) and operates on `project_machine` through a
//! grant-scoped MCP bridge backed by `agl`'s built-in machine tools (`fs.read`,
//! `fs.write`, `fs.edit`, `exec`, `computer_*`, `browser_*`) plus `glob`/`grep`.
//!
//! Security model (enforced on `project_machine`):
//! - Every remote workspace session gets an ephemeral, high-entropy `grant_token`
//!   bound to `(thread_id, canonical root, access)`.
//! - Every file/directory/cwd path is canonicalized and verified to stay inside
//!   `grant.root`, blocking `..` traversal, symlink escapes, and sensitive user
//!   directories (`~/.ssh`, `~/.codeany`, `~/.agl`, `~/.aws`, `~/.gnupg`).
//! - Pasted/attached thread files may be whitelisted for read-only `Read` only.
//! - Thread `access` (`read_only` / `ask` / `edit` / `full`) is enforced on
//!   `project_machine` in addition to the agent's own approval gate.
//! - Grants are revoked automatically when a thread is closed, settled, deleted,
//!   or switched back to local execution.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::{Instant, SystemTime},
};

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::{agl_bridge, automation, browser_use, computer_use, paths, remote};

const MAX_GLOB_RESULTS: usize = 500;
const MAX_GREP_MATCHES: usize = 200;
const MAX_GREP_FILES: usize = 5_000;
const MAX_INSTRUCTION_BYTES: usize = 32 * 1024;
const DEFAULT_BASH_TIMEOUT_MS: u64 = 120_000;
const MAX_BASH_TIMEOUT_MS: u64 = 600_000;

/// Built-in local tools disabled on Claude when running in Split Execution so
/// the remote agent never accidentally reads or mutates `agent_machine`'s disk.
pub const CLAUDE_DISALLOWED_LOCAL_TOOLS: &str = "Read,Edit,Write,Glob,Grep,Bash,NotebookEdit";

/// MCP server key used for the scoped remote workspace bridge.
pub const WORKSPACE_MCP_NAME: &str = "codeany_workspace";

#[derive(Clone, Debug)]
pub struct Grant {
    pub token: String,
    pub thread_id: u64,
    pub root: PathBuf,
    pub access: String,
    pub agent_machine: String,
    /// Canonical paths of user attachments explicitly allowed for read-only `Read`.
    pub allowed_files: HashSet<PathBuf>,
    pub created_at: Instant,
}

static GRANTS: LazyLock<Mutex<HashMap<String, Grant>>> = LazyLock::new(Default::default);

/// Issue (or refresh) an ephemeral workspace grant on `project_machine`.
pub fn issue_grant(
    thread_id: u64,
    root: &Path,
    access: &str,
    agent_machine: &str,
) -> Result<String> {
    let canonical_root = canonicalize_root(root)?;
    let mut grants = GRANTS.lock().unwrap();
    // Reuse the existing grant token for the same `(thread_id, root, agent_machine)`
    // so an active MCP server across turns keeps working seamlessly while picking
    // up access/attachment updates.
    if let Some(existing) = grants.values_mut().find(|g| {
        g.thread_id == thread_id
            && g.root == canonical_root
            && g.agent_machine == agent_machine
    }) {
        existing.access = access.to_string();
        return Ok(existing.token.clone());
    }
    // Drop any superseded grants for this thread before issuing a new one.
    grants.retain(|_, g| g.thread_id != thread_id);
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    grants.insert(
        token.clone(),
        Grant {
            token: token.clone(),
            thread_id,
            root: canonical_root,
            access: access.to_string(),
            agent_machine: agent_machine.to_string(),
            allowed_files: HashSet::new(),
            created_at: Instant::now(),
        },
    );
    Ok(token)
}

/// Update the access level of any active workspace grant for `thread_id`.
pub fn update_grant_access(thread_id: u64, access: &str) {
    let mut grants = GRANTS.lock().unwrap();
    for grant in grants.values_mut().filter(|g| g.thread_id == thread_id) {
        grant.access = access.to_string();
    }
}

/// Allow read-only access to specific attached files for `thread_id`.
pub fn allow_grant_files(thread_id: u64, files: &[PathBuf]) {
    if files.is_empty() {
        return;
    }
    let canonicals: Vec<PathBuf> = files
        .iter()
        .filter_map(|p| fs::canonicalize(p).ok())
        .collect();
    if canonicals.is_empty() {
        return;
    }
    let mut grants = GRANTS.lock().unwrap();
    for grant in grants.values_mut().filter(|g| g.thread_id == thread_id) {
        grant.allowed_files.extend(canonicals.iter().cloned());
    }
}

/// Revoke all active workspace grants for `thread_id`.
pub fn revoke_thread_grants(thread_id: u64) {
    GRANTS.lock().unwrap().retain(|_, g| g.thread_id != thread_id);
}

fn lookup_grant(token: &str) -> Result<Grant> {
    if token.trim().is_empty() {
        bail!("workspace grant token is required");
    }
    GRANTS
        .lock()
        .unwrap()
        .get(token)
        .cloned()
        .ok_or_else(|| anyhow!("workspace grant is missing or has been revoked"))
}

fn canonicalize_root(root: &Path) -> Result<PathBuf> {
    if !root.exists() {
        bail!("project folder does not exist: {}", root.display());
    }
    let canonical = fs::canonicalize(root)
        .with_context(|| format!("resolve project folder {}", root.display()))?;
    if !canonical.is_dir() {
        bail!("project path is not a directory: {}", canonical.display());
    }
    Ok(canonical)
}

/// Sensitive directories that remote workspace calls must never touch (unless
/// an individual file is explicitly whitelisted in `grant.allowed_files`).
fn sensitive_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_canon = |p: PathBuf| {
        if let Ok(c) = fs::canonicalize(&p) {
            dirs.push(c);
        } else {
            dirs.push(p);
        }
    };
    push_canon(paths::home());
    push_canon(agl::config::home());
    let home = paths::user_home();
    for rel in [".ssh", ".aws", ".gnupg", ".kube", ".docker"] {
        push_canon(home.join(rel));
    }
    dirs
}

/// Normalize a path lexically without hitting disk, rejecting any `..` that
/// escapes above root.
fn resolve_candidate(root: &Path, raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(root.to_path_buf());
    }
    if trimmed.contains('\0') {
        bail!("invalid path");
    }
    let expanded = if trimmed == "~" {
        paths::user_home()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        paths::user_home().join(rest)
    } else {
        let p = PathBuf::from(trimmed);
        if p.is_absolute() { p } else { root.join(p) }
    };
    // Reject explicit parent traversal components that can confuse symlink resolution.
    let mut normalized = PathBuf::new();
    for comp in expanded.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    bail!("path escapes workspace root: {raw}");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// Canonicalize `path` (or its nearest existing ancestor + trailing components
/// when creating a new file/folder).
fn canonicalize_existing_or_parent(path: &Path) -> Result<PathBuf> {
    if let Ok(real) = fs::canonicalize(path) {
        return Ok(real);
    }
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(real) = fs::canonicalize(cur) {
            let mut out = real;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return Ok(out);
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => bail!("cannot resolve path {}", path.display()),
        }
    }
}

/// Resolve `raw_path` and verify it stays strictly within `grant.root` (or, for
/// read-only access, matches an explicitly attached file in `grant.allowed_files`).
pub fn resolve_scoped_path(grant: &Grant, raw_path: &str, for_write: bool) -> Result<PathBuf> {
    let candidate = resolve_candidate(&grant.root, raw_path)?;
    let canonical = canonicalize_existing_or_parent(&candidate)?;

    if !for_write && grant.allowed_files.contains(&canonical) {
        return Ok(canonical);
    }

    if !canonical.starts_with(&grant.root) {
        bail!(
            "path {} is outside the granted workspace {}",
            raw_path,
            grant.root.display()
        );
    }

    // Even if someone opens their home directory as a workspace, protect
    // credential & daemon directories from remote workspace mutations/reads.
    for blocked in sensitive_dirs() {
        if canonical.starts_with(&blocked) && !grant.root.starts_with(&blocked) {
            bail!(
                "path {} is inside a protected directory and cannot be accessed remotely",
                raw_path
            );
        }
    }

    Ok(canonical)
}

fn require_write_access(grant: &Grant, tool: &str) -> Result<()> {
    if grant.access == "read_only" {
        bail!("`{tool}` is disabled because this thread is in Read only mode");
    }
    Ok(())
}

/// Read project instruction files (`CLAUDE.md` / `AGENTS.md`) from `root` to
/// provide native project conventions to a remote agent session.
pub fn read_project_instructions(root: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for name in ["CLAUDE.md", "AGENTS.md"] {
        let path = root.join(name);
        if let Ok(bytes) = fs::read(&path)
            && !bytes.is_empty()
            && let Ok(text) = String::from_utf8(bytes)
        {
            let truncated = if text.len() > MAX_INSTRUCTION_BYTES {
                let mut end = MAX_INSTRUCTION_BYTES;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                format!("{}\n\n[… truncated]", &text[..end])
            } else {
                text
            };
            out.push((name.to_string(), truncated));
        }
    }
    out
}

fn image_mime_for(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Execute one scoped remote-workspace tool call on `project_machine`,
/// delegating file and command operations to this machine's `agl` daemon.
pub async fn serve_tool_call(params: Value) -> Result<Value> {
    let token = params["grant"]
        .as_str()
        .ok_or_else(|| anyhow!("grant token is required"))?;
    let tool = params["tool"]
        .as_str()
        .ok_or_else(|| anyhow!("tool is required"))?;
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let grant = lookup_grant(token)?;

    match tool {
        "Read" | "read" => handle_read(&grant, &args).await,
        "Write" | "write" => handle_write(&grant, &args).await,
        "Edit" | "edit" => handle_edit(&grant, &args).await,
        "Glob" | "glob" => {
            let grant_clone = grant.clone();
            let args_clone = args.clone();
            tokio::task::spawn_blocking(move || handle_glob(&grant_clone, &args_clone))
                .await
                .unwrap_or_else(|e| Err(anyhow!("{e}")))
        }
        "Grep" | "grep" => {
            let grant_clone = grant.clone();
            let args_clone = args.clone();
            tokio::task::spawn_blocking(move || handle_grep(&grant_clone, &args_clone))
                .await
                .unwrap_or_else(|e| Err(anyhow!("{e}")))
        }
        "Bash" | "bash" | "exec" => handle_bash(&grant, &args).await,
        "Browser" | "browser" => handle_browser(&grant, &args).await,
        "Computer" | "computer" => handle_computer(&grant, &args).await,
        other => bail!("unknown remote workspace tool `{other}`"),
    }
}

async fn handle_read(grant: &Grant, args: &Value) -> Result<Value> {
    let raw = args["file_path"]
        .as_str()
        .or_else(|| args["path"].as_str())
        .ok_or_else(|| anyhow!("file_path is required"))?;
    let path = resolve_scoped_path(grant, raw, false)?;
    let agl = agl_bridge::backend(None);

    if let Some(mime) = image_mime_for(&path) {
        let reply = agl
            .call("fs.read", json!({ "path": path.to_string_lossy() }))
            .await?;
        let data = reply["content_base64"]
            .as_str()
            .ok_or_else(|| anyhow!("agl fs.read did not return image data"))?;
        return Ok(json!({
            "text": format!("Read image {} ({} bytes)", display_rel(&grant.root, &path), reply["size"].as_u64().unwrap_or(0)),
            "images": [{ "mime": mime, "data": data }],
        }));
    }

    let offset = args["offset"].as_u64().unwrap_or(1).max(1);
    let limit = args["limit"].as_u64().unwrap_or(2000).clamp(1, 10_000);
    let reply = agl
        .call(
            "fs.read",
            json!({
                "path": path.to_string_lossy(),
                "encoding": "utf8",
                "offset": offset,
                "limit": limit,
            }),
        )
        .await?;
    let content = reply["content"].as_str().unwrap_or("");
    let mut numbered = String::new();
    for (idx, line) in content.lines().enumerate() {
        let line_no = offset + idx as u64;
        numbered.push_str(&format!("{line_no:>6}\t{line}\n"));
    }
    if reply["truncated"].as_bool() == Some(true)
        && let Some(next) = reply["next_offset"].as_u64()
    {
        numbered.push_str(&format!("\n[… truncated; continue with offset={next}]"));
    }
    Ok(json!({ "text": numbered }))
}

async fn handle_write(grant: &Grant, args: &Value) -> Result<Value> {
    require_write_access(grant, "Write")?;
    let raw = args["file_path"]
        .as_str()
        .or_else(|| args["path"].as_str())
        .ok_or_else(|| anyhow!("file_path is required"))?;
    let content = args["content"]
        .as_str()
        .ok_or_else(|| anyhow!("content is required"))?;
    let path = resolve_scoped_path(grant, raw, true)?;
    let reply = agl_bridge::backend(None)
        .call(
            "fs.write",
            json!({
                "path": path.to_string_lossy(),
                "content": content,
            }),
        )
        .await?;
    let bytes = reply["size"].as_u64().unwrap_or(content.len() as u64);
    Ok(json!({
        "text": format!("Wrote {} ({bytes} bytes)", display_rel(&grant.root, &path)),
    }))
}

async fn handle_edit(grant: &Grant, args: &Value) -> Result<Value> {
    require_write_access(grant, "Edit")?;
    let raw = args["file_path"]
        .as_str()
        .or_else(|| args["path"].as_str())
        .ok_or_else(|| anyhow!("file_path is required"))?;
    let old_text = args["old_string"]
        .as_str()
        .or_else(|| args["old_text"].as_str())
        .or_else(|| args["old"].as_str())
        .ok_or_else(|| anyhow!("old_string is required"))?;
    let new_text = args["new_string"]
        .as_str()
        .or_else(|| args["new_text"].as_str())
        .or_else(|| args["new"].as_str())
        .ok_or_else(|| anyhow!("new_string is required"))?;
    let replace_all = args["replace_all"]
        .as_bool()
        .or_else(|| args["all"].as_bool())
        .unwrap_or(false);
    if old_text.is_empty() {
        bail!("old_string must not be empty");
    }
    let path = resolve_scoped_path(grant, raw, true)?;
    let agl = agl_bridge::backend(None);

    if replace_all {
        let current = fs::read_to_string(&path)
            .with_context(|| format!("read {}", path.display()))?;
        let count = current.matches(old_text).count();
        if count == 0 {
            bail!("old_string not found in {}", display_rel(&grant.root, &path));
        }
        let updated = current.replace(old_text, new_text);
        agl.call(
            "fs.write",
            json!({
                "path": path.to_string_lossy(),
                "content": updated,
            }),
        )
        .await?;
        Ok(json!({
            "text": format!(
                "Replaced {count} occurrence(s) in {}",
                display_rel(&grant.root, &path)
            ),
        }))
    } else {
        agl.call(
            "fs.edit",
            json!({
                "path": path.to_string_lossy(),
                "old_text": old_text,
                "new_text": new_text,
            }),
        )
        .await?;
        Ok(json!({
            "text": format!("Edited {}", display_rel(&grant.root, &path)),
        }))
    }
}

async fn handle_bash(grant: &Grant, args: &Value) -> Result<Value> {
    require_write_access(grant, "Bash")?;
    let command = args["command"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("command is required"))?;
    let cwd = match args["cwd"].as_str().filter(|s| !s.trim().is_empty()) {
        Some(raw) => resolve_scoped_path(grant, raw, false)?,
        None => grant.root.clone(),
    };
    if !cwd.is_dir() {
        bail!("cwd is not a directory: {}", cwd.display());
    }
    let timeout_ms = args["timeout_ms"]
        .as_u64()
        .or_else(|| args["timeout"].as_u64())
        .unwrap_or(DEFAULT_BASH_TIMEOUT_MS)
        .clamp(1_000, MAX_BASH_TIMEOUT_MS);

    let reply = agl_bridge::backend(None)
        .call(
            "exec",
            json!({
                "command": command,
                "cwd": cwd.to_string_lossy(),
                "timeout_ms": timeout_ms,
            }),
        )
        .await?;

    if let Some(err) = reply["error"].as_str().filter(|s| !s.is_empty()) {
        bail!("{err}");
    }
    let exit_code = reply["exit_code"].as_i64().unwrap_or(-1);
    let timed_out = reply["timed_out"].as_bool().unwrap_or(false);
    let stdout = reply["stdout"].as_str().unwrap_or("");
    let stderr = reply["stderr"].as_str().unwrap_or("");

    let mut text = String::new();
    if !stdout.is_empty() {
        text.push_str(stdout);
    }
    if !stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(stderr);
    }
    if timed_out {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("[command timed out after {timeout_ms}ms]"));
    } else if exit_code != 0 {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("[exit code: {exit_code}]"));
    }
    if text.is_empty() {
        text = "(no output)".to_string();
    }
    Ok(json!({
        "text": text,
        "exit_code": exit_code,
        "timed_out": timed_out,
    }))
}

async fn handle_browser(grant: &Grant, args: &Value) -> Result<Value> {
    let policy = automation::policy();
    if !policy.browser_use_enabled && !policy.headless_browser_enabled {
        bail!("Browser Use is disabled on this project device (Settings → Automation)");
    }
    let action = args["action"]
        .as_str()
        .ok_or_else(|| anyhow!("action is required"))?;
    let mode = args["mode"].as_str().unwrap_or("auto");
    let session = format!("thread:{}", grant.thread_id);
    let include_images = args["screenshot"].as_bool().unwrap_or(false);
    let reply = browser_use::call(action, args.clone(), mode, &session, include_images).await?;
    Ok(extract_automation_output(reply))
}

async fn handle_computer(grant: &Grant, args: &Value) -> Result<Value> {
    if !computer_use::supported() || !automation::policy().computer_use_enabled {
        bail!("Computer Use is not enabled on this project device (Settings → Automation)");
    }
    let action = args["action"]
        .as_str()
        .ok_or_else(|| anyhow!("action is required"))?;
    let session = format!("thread:{}", grant.thread_id);
    let include_images = args["screenshot"].as_bool().unwrap_or(true);
    let reply = computer_use::call(action, args.clone(), &session, include_images).await?;
    Ok(extract_automation_output(reply))
}

fn extract_automation_output(mut reply: Value) -> Value {
    let mut images = Vec::new();
    if let Some(arr) = reply.get_mut("images").and_then(Value::as_array_mut) {
        for item in arr.drain(..) {
            if let Some(data) = item["data"].as_str() {
                let mime = item["mime"].as_str().unwrap_or("image/png");
                images.push(json!({ "mime": mime, "data": data }));
            }
        }
    }
    let text = serde_json::to_string_pretty(&reply).unwrap_or_else(|_| reply.to_string());
    if images.is_empty() {
        json!({ "text": text })
    } else {
        json!({ "text": text, "images": images })
    }
}

fn display_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.display().to_string())
}

// ---- Glob & Grep (used by both remote_workspace and agl ToolProvider) ------

fn glob_to_regex(pattern: &str) -> Result<regex::Regex> {
    let normalized = pattern.trim().replace('\\', "/");
    let normalized = normalized.trim_start_matches("./");
    let mut re = String::from("^");
    let chars: Vec<char> = normalized.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    if i + 2 < chars.len() && chars[i + 2] == '/' {
                        re.push_str("(?:.*/)?");
                        i += 3;
                    } else {
                        re.push_str(".*");
                        i += 2;
                    }
                } else {
                    re.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                re.push_str("[^/]");
                i += 1;
            }
            '{' => {
                if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '}') {
                    let body: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                    let alts: Vec<String> = body.split(',').map(regex::escape).collect();
                    re.push_str("(?:");
                    re.push_str(&alts.join("|"));
                    re.push(')');
                    i += rel_end + 2;
                } else {
                    re.push_str(r"\{");
                    i += 1;
                }
            }
            c => {
                re.push_str(&regex::escape(&c.to_string()));
                i += 1;
            }
        }
    }
    re.push('$');
    regex::Regex::new(&re).with_context(|| format!("invalid glob pattern `{pattern}`"))
}

fn skipped_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "node_modules" | "target" | ".next" | "dist" | "__pycache__" | ".venv" | "venv"
    )
}

pub fn run_glob(root: &Path, pattern: &str, limit: usize) -> Result<Vec<String>> {
    let re = glob_to_regex(pattern)?;
    let match_basename = !pattern.contains('/') && !pattern.contains('\\');
    let mut found: Vec<(SystemTime, String)> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;

    while let Some(dir) = stack.pop() {
        if visited >= 40_000 {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if !skipped_dir(&name_s) {
                    stack.push(p);
                }
                continue;
            }
            visited += 1;
            let rel = match p.strip_prefix(root) {
                Ok(r) => r.to_string_lossy().replace('\\', "/"),
                Err(_) => continue,
            };
            let matched = re.is_match(&rel) || (match_basename && re.is_match(&name_s));
            if matched {
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                found.push((mtime, rel));
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    found.truncate(limit.clamp(1, MAX_GLOB_RESULTS));
    Ok(found.into_iter().map(|(_, rel)| rel).collect())
}

fn handle_glob(grant: &Grant, args: &Value) -> Result<Value> {
    let pattern = args["pattern"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("pattern is required"))?;
    let search_root = match args["path"].as_str().filter(|s| !s.trim().is_empty()) {
        Some(raw) => resolve_scoped_path(grant, raw, false)?,
        None => grant.root.clone(),
    };
    let limit = args["limit"].as_u64().unwrap_or(200) as usize;
    let matches = run_glob(&search_root, pattern, limit)?;
    let text = if matches.is_empty() {
        "No files matched.".to_string()
    } else {
        matches.join("\n")
    };
    Ok(json!({ "text": text, "matches": matches }))
}

pub fn run_grep(
    root: &Path,
    pattern: &str,
    glob: Option<&str>,
    ignore_case: bool,
    output_mode: &str,
    context_lines: usize,
    limit: usize,
) -> Result<String> {
    let max_results = limit.clamp(1, MAX_GREP_MATCHES);
    // Prefer ripgrep (`rg`) on the target machine for speed & .gitignore support.
    let mut cmd = crate::command("rg");
    cmd.current_dir(root)
        .arg("--color=never")
        .arg("--no-heading");
    match output_mode {
        "files_with_matches" => {
            cmd.arg("--files-with-matches");
        }
        "count" => {
            cmd.arg("--count");
        }
        _ => {
            cmd.arg("--line-number");
            if context_lines > 0 {
                cmd.arg("-C").arg(context_lines.min(10).to_string());
            }
        }
    }
    if ignore_case {
        cmd.arg("-i");
    }
    if let Some(g) = glob.filter(|s| !s.trim().is_empty()) {
        cmd.arg("--glob").arg(g);
    }
    cmd.arg("--").arg(pattern).arg(".");
    if let Ok(output) = cmd.output()
        && matches!(output.status.code(), Some(0 | 1))
    {
        let raw = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<&str> = raw.lines().take(max_results).collect();
        if lines.is_empty() {
            return Ok("No matches found.".to_string());
        }
        let mut out = lines.join("\n");
        if raw.lines().count() > max_results {
            out.push_str(&format!("\n[… truncated at {max_results} lines]"));
        }
        return Ok(out);
    }

    // Pure-Rust fallback when `rg` is not installed.
    let re_pat = if ignore_case {
        format!("(?i){pattern}")
    } else {
        pattern.to_string()
    };
    let re = regex::Regex::new(&re_pat).with_context(|| format!("invalid grep regex `{pattern}`"))?;
    let glob_re = glob
        .filter(|s| !s.trim().is_empty())
        .map(glob_to_regex)
        .transpose()?;

    let mut out = Vec::new();
    let mut visited = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if out.len() >= max_results || visited >= MAX_GREP_FILES {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            if out.len() >= max_results || visited >= MAX_GREP_FILES {
                break;
            }
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else { continue };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if !skipped_dir(&name_s) {
                    stack.push(p);
                }
                continue;
            }
            if !meta.is_file() || meta.len() > 1024 * 1024 {
                continue;
            }
            let rel = match p.strip_prefix(root) {
                Ok(r) => r.to_string_lossy().replace('\\', "/"),
                Err(_) => continue,
            };
            if let Some(gre) = &glob_re
                && !(gre.is_match(&rel) || gre.is_match(&name_s))
            {
                continue;
            }
            visited += 1;
            let Ok(text) = fs::read_to_string(&p) else { continue };
            let mut file_hits = 0usize;
            for (idx, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    file_hits += 1;
                    if output_mode == "files_with_matches" {
                        out.push(rel.clone());
                        break;
                    } else if output_mode != "count" {
                        let snippet: String = line.chars().take(300).collect();
                        out.push(format!("{rel}:{}:{snippet}", idx + 1));
                        if out.len() >= max_results {
                            break;
                        }
                    }
                }
            }
            if output_mode == "count" && file_hits > 0 {
                out.push(format!("{rel}:{file_hits}"));
            }
        }
    }
    if out.is_empty() {
        Ok("No matches found.".to_string())
    } else {
        Ok(out.join("\n"))
    }
}

fn handle_grep(grant: &Grant, args: &Value) -> Result<Value> {
    let pattern = args["pattern"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("pattern is required"))?;
    let search_root = match args["path"].as_str().filter(|s| !s.trim().is_empty()) {
        Some(raw) => resolve_scoped_path(grant, raw, false)?,
        None => grant.root.clone(),
    };
    let glob = args["glob"].as_str();
    let ignore_case = args["-i"]
        .as_bool()
        .or_else(|| args["ignore_case"].as_bool())
        .unwrap_or(false);
    let output_mode = args["output_mode"].as_str().unwrap_or("content");
    let context_lines = args["-C"]
        .as_u64()
        .or_else(|| args["context"].as_u64())
        .unwrap_or(0) as usize;
    let limit = args["head_limit"]
        .as_u64()
        .or_else(|| args["limit"].as_u64())
        .unwrap_or(100) as usize;

    let text = run_grep(&search_root, pattern, glob, ignore_case, output_mode, context_lines, limit)?;
    Ok(json!({ "text": text }))
}

// ---- Register `glob` & `grep` into agl's host ToolProvider registry --------

/// Register `glob` and `grep` onto `agl`'s host `ToolProvider` registry so
/// `agl` consumers can discover them alongside `read`, `write`, `edit`, `exec`,
/// `computer_*`, and `browser_*`.
pub fn register_agl_provider() {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    if REGISTERED.set(()).is_err() {
        return;
    }
    let _ = agl::machine::provider::register_provider(Arc::new(AglWorkspaceSearchProvider));
}

struct AglWorkspaceSearchProvider;

impl agl::machine::provider::ToolProvider for AglWorkspaceSearchProvider {
    fn tools(&self) -> Vec<agl::machine::provider::ToolDef> {
        vec![
            agl::machine::provider::ToolDef {
                name: "glob".into(),
                description: "Find files matching a glob pattern (e.g. `**/*.rs`) under a directory, sorted by modification time.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["pattern", "path"],
                    "properties": {
                        "pattern": { "type": "string" },
                        "path": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 500 }
                    }
                }),
            },
            agl::machine::provider::ToolDef {
                name: "grep".into(),
                description: "Search file contents by regex under a directory (uses ripgrep when installed).".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["pattern", "path"],
                    "properties": {
                        "pattern": { "type": "string" },
                        "path": { "type": "string" },
                        "glob": { "type": "string" },
                        "ignore_case": { "type": "boolean" },
                        "output_mode": { "type": "string", "enum": ["content", "files_with_matches", "count"] },
                        "context": { "type": "integer", "minimum": 0, "maximum": 10 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                    }
                }),
            },
        ]
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        _ctx: agl::machine::provider::CallContext,
    ) -> agl::machine::provider::BoxFuture<'a, Result<Value>> {
        let name = name.to_string();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || match name.as_str() {
                "glob" => {
                    let pattern = args["pattern"]
                        .as_str()
                        .ok_or_else(|| anyhow!("pattern is required"))?;
                    let path = args["path"]
                        .as_str()
                        .ok_or_else(|| anyhow!("path is required"))?;
                    let root = resolve_candidate(&paths::user_home(), path)?;
                    let limit = args["limit"].as_u64().unwrap_or(200) as usize;
                    let matches = run_glob(&root, pattern, limit)?;
                    Ok(json!({ "matches": matches }))
                }
                "grep" => {
                    let pattern = args["pattern"]
                        .as_str()
                        .ok_or_else(|| anyhow!("pattern is required"))?;
                    let path = args["path"]
                        .as_str()
                        .ok_or_else(|| anyhow!("path is required"))?;
                    let root = resolve_candidate(&paths::user_home(), path)?;
                    let glob = args["glob"].as_str();
                    let ignore_case = args["ignore_case"].as_bool().unwrap_or(false);
                    let output_mode = args["output_mode"].as_str().unwrap_or("content");
                    let context = args["context"].as_u64().unwrap_or(0) as usize;
                    let limit = args["limit"].as_u64().unwrap_or(100) as usize;
                    let text = run_grep(&root, pattern, glob, ignore_case, output_mode, context, limit)?;
                    Ok(json!({ "output": text }))
                }
                other => bail!("unknown workspace search tool `{other}`"),
            })
            .await
            .unwrap_or_else(|e| Err(anyhow!("{e}")))
        })
    }
}

// ---- Agent-machine side: prepare shadow session + MCP launch args ----------

fn shadow_dir(thread_id: u64) -> PathBuf {
    paths::home()
        .join("remote-sessions")
        .join(format!("t_{thread_id}"))
}

pub fn cleanup_shadow_dir(thread_id: u64) {
    let _ = fs::remove_dir_all(shadow_dir(thread_id));
}

/// Resolve how `agent_machine` can call back to `project_machine`, create an
/// empty shadow working directory, and generate agent-specific `extra_args`
/// using `agent_machine`'s own `codeany` executable.
pub async fn prepare_agent_session(params: Value) -> Result<Value> {
    let agent = params["agent"]
        .as_str()
        .ok_or_else(|| anyhow!("agent is required"))?;
    let thread_id = params["thread_id"]
        .as_u64()
        .ok_or_else(|| anyhow!("thread_id is required"))?;
    let project_dir = params["project_dir"]
        .as_str()
        .ok_or_else(|| anyhow!("project_dir is required"))?;
    let access = params["access"].as_str().unwrap_or("full");
    let grant = params["grant"]
        .as_str()
        .ok_or_else(|| anyhow!("grant is required"))?;
    let with_browser = params["with_browser"].as_bool().unwrap_or(false);
    let with_computer = params["with_computer"].as_bool().unwrap_or(false);
    let identities: Vec<String> = params["project_identities"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let project_name = params["project_machine_name"]
        .as_str()
        .unwrap_or("the project machine");

    // Verify `agent_machine` can reach `project_machine` back over nex/peer.
    let devices = remote::devices().await.unwrap_or_default();
    let target = devices.iter().find(|d| {
        !d.is_self
            && identities.iter().any(|cand| {
                d.id == *cand
                    || d.peer.as_ref().is_some_and(|p| p.is(cand))
                    || d.name.eq_ignore_ascii_case(cand)
            })
    });
    let resolved_device = match target {
        Some(d) if d.usable() => d.id.clone(),
        Some(d) => bail!(
            "{} cannot be reached from this agent machine ({}): turn on “Share this machine” on {}",
            d.name,
            remote::this_name(),
            d.name
        ),
        None => bail!(
            "{project_name} is not connected to {} — sign into the same account or pair them in Settings → Devices",
            remote::this_name()
        ),
    };

    // Create a clean empty shadow working directory on `agent_machine`.
    // Never sync source code or secrets here — only optional CLAUDE.md / AGENTS.md.
    let dir = shadow_dir(thread_id);
    fs::create_dir_all(&dir)
        .with_context(|| format!("create remote session dir {}", dir.display()))?;
    for stale in ["CLAUDE.md", "AGENTS.md"] {
        let _ = fs::remove_file(dir.join(stale));
    }
    if let Some(files) = params["instructions"].as_array() {
        for item in files {
            if let (Some(name), Some(content)) = (item["name"].as_str(), item["content"].as_str())
                && matches!(name, "CLAUDE.md" | "AGENTS.md")
            {
                let _ = fs::write(dir.join(name), content);
            }
        }
    }

    let exe = std::env::current_exe()
        .context("locate codeany executable on agent machine")?
        .to_string_lossy()
        .into_owned();
    let codeany_home = std::env::var_os("CODEANY_HOME").map(|v| v.to_string_lossy().into_owned());
    let protocol = agl_bridge::agent_protocol(agent);

    let mut mcp_args = vec![
        "mcp".to_string(),
        "--remote-workspace".to_string(),
        "--device".to_string(),
        resolved_device.clone(),
        "--cwd".to_string(),
        project_dir.to_string(),
        "--grant".to_string(),
        grant.to_string(),
        "--access".to_string(),
        access.to_string(),
    ];
    if with_browser {
        mcp_args.push("--with-browser".to_string());
    }
    if with_computer {
        mcp_args.push("--with-computer".to_string());
    }

    let (extra_args, session_access, hard_isolated, has_workspace_mcp) = match protocol {
        Some(agl::agents::Protocol::Claude) => {
            let mut server = json!({
                "command": exe,
                "args": mcp_args,
            });
            if let Some(home) = &codeany_home {
                server["env"] = json!({ "CODEANY_HOME": home });
            }
            let config = json!({ "mcpServers": { WORKSPACE_MCP_NAME: server } });
            let mut args = vec![
                "--mcp-config".to_string(),
                config.to_string(),
                "--disallowedTools".to_string(),
                CLAUDE_DISALLOWED_LOCAL_TOOLS.to_string(),
            ];
            let allowed = claude_allowed_workspace_tools(access, with_browser, with_computer);
            if !allowed.is_empty() {
                args.push("--allowedTools".to_string());
                args.push(allowed);
            }
            (args, access.to_string(), true, true)
        }
        Some(agl::agents::Protocol::Codex) => {
            let mut args = vec![
                "-c".to_string(),
                format!(
                    "mcp_servers.{WORKSPACE_MCP_NAME}.command={}",
                    serde_json::to_string(&exe).unwrap_or_default()
                ),
                "-c".to_string(),
                format!(
                    "mcp_servers.{WORKSPACE_MCP_NAME}.args={}",
                    serde_json::to_string(&mcp_args).unwrap_or_default()
                ),
            ];
            if let Some(home) = &codeany_home {
                args.push("-c".to_string());
                args.push(format!(
                    "mcp_servers.{WORKSPACE_MCP_NAME}.env.CODEANY_HOME={}",
                    serde_json::to_string(home).unwrap_or_default()
                ));
            }
            // Keep Codex's local sandbox read-only on `agent_machine` while its
            // remote workspace MCP operates on `project_machine` per `grant`.
            (args, "read_only".to_string(), false, true)
        }
        _ => {
            // Other protocols (ACP / Cursor / Pi): run inside the empty shadow
            // cwd and guide them via briefing to use `codeany` CLI / MCP.
            (Vec::new(), access.to_string(), false, false)
        }
    };

    Ok(json!({
        "cwd": dir.to_string_lossy(),
        "extra_args": extra_args,
        "session_access": session_access,
        "protocol": protocol.map(agl_bridge::protocol_name),
        "hard_isolated": hard_isolated,
        "has_workspace_mcp": has_workspace_mcp,
        "resolved_project_device": resolved_device,
    }))
}

fn claude_allowed_workspace_tools(access: &str, with_browser: bool, with_computer: bool) -> String {
    let prefix = format!("mcp__{WORKSPACE_MCP_NAME}__");
    match access {
        "full" => format!("{prefix}*"),
        "edit" => {
            let mut list = vec![
                format!("{prefix}Read"),
                format!("{prefix}Edit"),
                format!("{prefix}Write"),
                format!("{prefix}Glob"),
                format!("{prefix}Grep"),
            ];
            if with_browser {
                list.push(format!("{prefix}Browser"));
            }
            if with_computer {
                list.push(format!("{prefix}Computer"));
            }
            list.join(",")
        }
        "ask" | "read_only" => format!("{prefix}Read,{prefix}Glob,{prefix}Grep"),
        _ => String::new(),
    }
}

/// Build the opening briefing prepended to a Split Execution session so the
/// remote agent clearly knows the target project machine, OS, path, and tools.
pub fn remote_session_briefing(
    project_machine_name: &str,
    project_dir: &Path,
    project_os: &str,
    has_workspace_mcp: bool,
    hard_isolated: bool,
    with_browser: bool,
    with_computer: bool,
) -> String {
    let mut extra_tools = String::new();
    if with_browser {
        extra_tools.push_str(", `Browser`");
    }
    if with_computer {
        extra_tools.push_str(", `Computer`");
    }
    if has_workspace_mcp {
        let isolation = if hard_isolated {
            "Your local file/shell tools on this runner machine are disabled."
        } else {
            "Do NOT use local file or shell tools on this runner machine — always use the `codeany_workspace` MCP tools instead."
        };
        format!(
            "<codeany-remote-workspace>\n\
             This session is running in CodeAny Split Execution mode:\n\
             - Project device: {project_machine_name} ({project_os})\n\
             - Project directory: {dir}\n\
             - {isolation}\n\
             - Use the `{WORKSPACE_MCP_NAME}` MCP tools (`Read`, `Edit`, `Write`, `Glob`, `Grep`, `Bash`{extra_tools}) \
               for all project file reads/edits and commands. Relative paths resolve inside `{dir}` automatically, \
               and access is strictly sandboxed to this project directory.\n\
             </codeany-remote-workspace>\n\n",
            dir = project_dir.display(),
        )
    } else {
        format!(
            "<codeany-remote-workspace>\n\
             This session is running in CodeAny Split Execution mode:\n\
             - Project device: {project_machine_name} ({project_os})\n\
             - Project directory: {dir}\n\
             - Do NOT edit files on this runner machine. Use `codeany fs --device {project_machine_name}` \
               and `codeany term --device {project_machine_name}` to inspect, edit, and run commands inside `{dir}`.\n\
             </codeany-remote-workspace>\n\n",
            dir = project_dir.display(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "codeany-rw-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn scoped_path_blocks_traversal_and_symlink_escape() {
        let root = temp_dir("root");
        let outside = temp_dir("outside");
        let inside_file = root.join("src/main.rs");
        fs::create_dir_all(inside_file.parent().unwrap()).unwrap();
        fs::write(&inside_file, "fn main() {}\n").unwrap();
        let outside_file = outside.join("secret.txt");
        fs::write(&outside_file, "top-secret").unwrap();

        let token = issue_grant(9001, &root, "full", "dev_win").unwrap();
        let grant = lookup_grant(&token).unwrap();

        // Relative and absolute paths inside root work.
        assert_eq!(
            resolve_scoped_path(&grant, "src/main.rs", false).unwrap(),
            fs::canonicalize(&inside_file).unwrap()
        );
        // Non-existent nested file for Write works.
        assert!(resolve_scoped_path(&grant, "src/new_dir/mod.rs", true).is_ok());

        // Parent traversal outside root is rejected.
        assert!(resolve_scoped_path(&grant, "../outside/secret.txt", false).is_err());
        assert!(resolve_scoped_path(&grant, outside_file.to_str().unwrap(), false).is_err());

        // Symlink inside root pointing outside root is rejected.
        #[cfg(unix)]
        {
            let link = root.join("escape_link");
            std::os::unix::fs::symlink(&outside_file, &link).unwrap();
            assert!(resolve_scoped_path(&grant, "escape_link", false).is_err());
            assert!(resolve_scoped_path(&grant, "escape_link", true).is_err());
        }

        // Whitelisted attachment is readable, NEVER writable.
        allow_grant_files(9001, std::slice::from_ref(&outside_file));
        let updated = lookup_grant(&token).unwrap();
        assert!(resolve_scoped_path(&updated, outside_file.to_str().unwrap(), false).is_ok());
        assert!(resolve_scoped_path(&updated, outside_file.to_str().unwrap(), true).is_err());

        // Revocation invalidates token immediately.
        revoke_thread_grants(9001);
        assert!(lookup_grant(&token).is_err());

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn access_level_enforcement_and_glob_grep() {
        let root = temp_dir("search");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn hello_world() {}\n").unwrap();
        fs::write(root.join("src/app.ts"), "export const x = 42;\n").unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "hello_world\n").unwrap();

        let token = issue_grant(9002, &root, "read_only", "dev_win").unwrap();
        let grant = lookup_grant(&token).unwrap();
        assert!(require_write_access(&grant, "Write").is_err());
        assert!(require_write_access(&grant, "Bash").is_err());

        update_grant_access(9002, "full");
        let grant = lookup_grant(&token).unwrap();
        assert!(require_write_access(&grant, "Write").is_ok());

        let rs_files = run_glob(&grant.root, "**/*.rs", 50).unwrap();
        assert_eq!(rs_files, vec!["src/lib.rs"]);

        let grep_out = run_grep(&grant.root, "hello_world", Some("*.rs"), false, "content", 0, 50).unwrap();
        assert!(grep_out.contains("lib.rs"));
        assert!(!grep_out.contains("node_modules"));

        revoke_thread_grants(9002);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_allowed_tools_respects_access_mode() {
        assert_eq!(claude_allowed_workspace_tools("full", true, true), "mcp__codeany_workspace__*");
        let edit = claude_allowed_workspace_tools("edit", false, false);
        assert!(edit.contains("mcp__codeany_workspace__Edit"));
        assert!(!edit.contains("Bash"));
        let ask = claude_allowed_workspace_tools("ask", true, true);
        assert!(ask.contains("mcp__codeany_workspace__Read"));
        assert!(!ask.contains("Edit"));
        assert!(!ask.contains("Bash"));
    }
}
