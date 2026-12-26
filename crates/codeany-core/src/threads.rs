//! Agent conversations, persisted as one JSON file in Application Support.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use agl::protocol::{AgentEvent, ToolImage};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::Db;
use crate::i18n::{t, tf};

/// agl's access levels, with the names shown in the UI.
pub const ACCESS_LEVELS: [(&str, &str); 4] = [
    ("full", "Full access"),
    ("edit", "Auto edit"),
    ("ask", "Ask first"),
    ("read_only", "Read only"),
];

/// An access level's name in the current language.
pub fn access_name(access: &str) -> &'static str {
    t(ACCESS_LEVELS
        .iter()
        .find(|(id, _)| *id == access)
        .map(|(_, name)| *name)
        .unwrap_or("Full access"))
}

/// A thread's title for display. The titles CodeAny gives threads itself are
/// stored in English and shown in the current language.
pub fn display_title(title: &str) -> String {
    match title {
        "New thread" => t("New thread").into(),
        "Image" => t("Image").into(),
        other => other.to_string(),
    }
}

/// A display name for an agl agent id, for when detection has not run.
pub fn agent_name(id: &str) -> String {
    match id {
        "claude" => "Claude Code".into(),
        "codex" => "Codex".into(),
        "gemini" => "Gemini CLI".into(),
        "antigravity" => "Antigravity".into(),
        "kiro" => "Kiro CLI".into(),
        "opencode" => "OpenCode".into(),
        "cursor" => "Cursor Agent".into(),
        "kimi" => "Kimi Code".into(),
        "grok" => "Grok Build".into(),
        "fastclaw" => "FastClaw".into(),
        "grok_bot" => "Grok Bot".into(),
        other => other.into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolStatus {
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    pub status: String,
}

/// External IM channel metadata for a message that arrived from an IM bridge
/// (e.g. WeChat or Telegram via `imc` sidecar).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImSource {
    /// Channel slug: `"wechat"`, `"telegram"`, etc.
    pub channel: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sender_name: String,
}

impl ImSource {
    pub fn channel_label(&self) -> String {
        match self.channel.as_str() {
            "wechat" => "WeChat".into(),
            "telegram" => "Telegram".into(),
            "feishu" => "Feishu".into(),
            "slack" => "Slack".into(),
            "discord" => "Discord".into(),
            other => other.to_string(),
        }
    }
}

/// What the user sent: text, and the files attached to it (`images`: pasted
/// images at first, any file since; the name stays for saved threads).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<PathBuf>,
    /// The scheduled task that sent it, by id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// It starts a new session of the thread: the agent does not remember
    /// what came before it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh: bool,
    /// When the message was sent (Unix seconds), recorded for scheduled runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    /// Source device ID for paths in `images` that originated on a remote
    /// device (e.g. dragged from a remote file tree). Consumed when dispatching
    /// so files already on the target device are passed straight through.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub attachment_machines: std::collections::HashMap<PathBuf, String>,
    /// Present when this message originated from an external IM channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub im_source: Option<ImSource>,
    /// Compact the conversation (`/compact`) immediately before sending this
    /// message; consumed atomically by the engine on enqueue.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compact_first: bool,
}

impl From<String> for UserMessage {
    fn from(text: String) -> Self {
        Self { text, ..Default::default() }
    }
}

impl From<&str> for UserMessage {
    fn from(text: &str) -> Self {
        text.to_string().into()
    }
}

impl UserMessage {
    /// The prompt for the agent: the text, then where to find each image.
    /// agl prompts are text only, so the agent reads the images from disk.
    pub fn prompt(&self) -> String {
        let mut prompt = self.text.clone();
        if !self.images.is_empty() {
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            let all_images = self.images.iter().all(|p| is_image_path(p));
            prompt.push_str(match (all_images, self.images.len() == 1) {
                (true, true) => "The user attached an image. Open it with your image-viewing or file-reading tool:",
                (true, false) => "The user attached images. Open them with your image-viewing or file-reading tool:",
                (false, true) => "The user attached a file. Open it with your file-reading tool:",
                (false, false) => "The user attached files. Open them with your file-reading tool:",
            });
            for path in &self.images {
                prompt.push_str(&format!("\n- {}", path.display()));
            }
        }
        prompt
    }

    /// The message behind a prompt another device (or window) sent into a
    /// shared session: without the device briefing and handoff transcript
    /// CodeAny prepends, and with the attachment list it appends taken back
    /// out into `images`.
    pub fn from_prompt(prompt: &str) -> Self {
        let mut text = prompt;
        for (start, end) in [
            ("<codeany-devices>", "</codeany-devices>\n\n"),
            ("<codeany-tasks>", "</codeany-tasks>\n\n"),
            ("<codeany-peers>", "</codeany-peers>\n\n"),
            ("<codeany-connectors>", "</codeany-connectors>\n\n"),
            ("<codeany-remote-workspace>", "</codeany-remote-workspace>\n\n"),
            ("Context handoff:", "</transcript>\n\n"),
        ] {
            if text.starts_with(start)
                && let Some(at) = text.find(end)
            {
                text = &text[at + end.len()..];
            }
        }
        const LEADS: [&str; 4] = [
            "The user attached an image. Open it with your image-viewing or file-reading tool:",
            "The user attached images. Open them with your image-viewing or file-reading tool:",
            "The user attached a file. Open it with your file-reading tool:",
            "The user attached files. Open them with your file-reading tool:",
        ];
        for lead in LEADS {
            let at = if text.starts_with(lead) {
                Some(0)
            } else {
                text.rfind(&format!("\n\n{lead}")).map(|at| at + 2)
            };
            let Some(at) = at else { continue };
            let list = &text[at + lead.len()..];
            let images: Option<Vec<PathBuf>> = list
                .strip_prefix("\n- ")
                .map(|rest| rest.split("\n- ").map(PathBuf::from).collect());
            if let Some(images) = images.filter(|paths| paths.iter().all(|p| !p.as_os_str().is_empty())) {
                return Self { text: text[..at.saturating_sub(2)].to_string(), images, ..Default::default() };
            }
        }
        text.into()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ChatItem {
    User(UserMessage),
    Assistant(String),
    Thinking(String),
    Tool {
        id: String,
        title: String,
        detail: Option<String>,
        path: Option<PathBuf>,
        output: Option<String>,
        status: ToolStatus,
        /// Code the tool ran (Codex computer/browser use).
        #[serde(default)]
        code: Option<String>,
        /// Images the tool returned, saved under Application Support.
        #[serde(default)]
        images: Vec<PathBuf>,
    },
    Approval {
        request_id: String,
        title: String,
        detail: Option<String>,
        options: Vec<String>,
        /// allow | allow_session | deny, once answered.
        decision: Option<String>,
    },
    /// Native structured question asked by an agent (Claude `AskUserQuestion`,
    /// Codex `item/tool/requestUserInput`, etc.).
    Question {
        request_id: String,
        questions: Vec<agl::protocol::QuestionItem>,
        /// Map of question id/prompt -> selected labels or custom reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<HashMap<String, Vec<String>>>,
        /// `client` | `timeout` | `cancelled`, once resolved.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_by: Option<String>,
    },
    Plan(Vec<PlanEntry>),
    /// The end of a turn: how long the agent worked, and when (unix secs).
    TurnEnd {
        ms: Option<u64>,
        #[serde(default)]
        at: Option<u64>,
        /// The tokens the turn took, when its agent says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TurnUsage>,
    },
    /// The thread moved to another agent or model.
    Handoff {
        from_agent: String,
        from_label: String,
        to_agent: String,
        to_label: String,
    },
    Error(String),
}

/// A git worktree threads work in, on a branch of its own, so threads on
/// one project do not edit the same files, unless they share one to go on
/// with the same work. It is removed with the last thread in it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Worktree {
    /// `wt_…`: several threads can work in one worktree, each carrying it.
    /// Empty for one made before worktrees had ids, until it is given one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// The repository's main checkout.
    pub repo: PathBuf,
    /// Where the worktree is checked out: `~/.codeany/worktrees/<its
    /// id>/<repository's folder>` (before it had an id,
    /// `~/.codeany/worktrees/<repository's folder>/<the id of the thread
    /// that made it>`).
    pub path: PathBuf,
    pub branch: String,
    /// The project folder resolved inside the checkout by the owning device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_dir: Option<PathBuf>,
}

// Preparing and deleting a worktree both touch the repository's worktree list.
static WORKTREE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// How many characters of a worktree's id end its branch's name, to keep
/// branches of the same title apart.
const BRANCH_SUFFIX: usize = 6;

impl Worktree {
    /// A new worktree of `project` for thread `thread`, its branch named after `title`.
    #[cfg(test)]
    pub fn plan(project: &Path, thread: u64, title: &str) -> Option<Self> {
        let git = crate::git::ProjectGit::read(project)?;
        Some(Self::from_project(&git, thread, title))
    }

    /// A new worktree of the repository of the project `git` reads, made for
    /// thread `thread`, its branch named after `title`, in the worktrees
    /// folder of the device that has it. A device from before worktrees had
    /// ids keeps them by the thread's id, and takes only those.
    pub fn from_project(git: &crate::git::ProjectGit, thread: u64, title: &str) -> Self {
        let mut slug = String::new();
        for c in title.chars() {
            if c.is_ascii_alphanumeric() {
                slug.push(c.to_ascii_lowercase());
            } else if !slug.is_empty() && !slug.ends_with('-') {
                slug.push('-');
            }
            if slug.len() >= 32 {
                break;
            }
        }
        let slug = slug.trim_end_matches('-');
        let id = crate::ids::new(crate::ids::WORKTREE);
        let by_thread = git.shared_worktrees.is_none();
        let suffix = if by_thread { (thread % 1_000_000).to_string() } else { id[id.len() - BRANCH_SUFFIX..].to_string() };
        let branch = if slug.is_empty() {
            format!("codeany/worktree-{suffix}")
        } else {
            format!("codeany/{slug}-{suffix}")
        };
        // Join with the separator of the device that owns the checkout.
        let separator = git.path_separator.to_string();
        let repo = git.repo.to_string_lossy();
        // Git for Windows can return forward slashes in its repository path.
        let separator_on_owner = |c| c == git.path_separator || (git.path_separator == '\\' && c == '/');
        let folder = repo.trim_end_matches(separator_on_owner).rsplit(separator_on_owner)
            .next().filter(|f| !f.is_empty()).unwrap_or("repo");
        let mut path = git.shared_worktrees.as_ref().unwrap_or(&git.worktrees).clone().into_os_string();
        path.push(&separator);
        if by_thread {
            path.push(thread.to_string());
        } else {
            path.push(&id);
            path.push(&separator);
            path.push(folder);
        }
        Self { id, repo: git.repo.clone(), path: path.into(), branch, checkout_dir: None }
    }

    /// Whether this is a worktree of `project`'s repository that CodeAny
    /// made, as a request from another device must show before it is
    /// checked out or removed: in the worktrees folder by its id (or where
    /// one was made before, by its thread's), on a `codeany/` branch that
    /// ends as that id does.
    pub fn validate_on_host(&self, project: &Path) -> Result<(), String> {
        let invalid = || "Invalid worktree for this project".to_string();
        let repo = crate::git::toplevel(None, project).ok_or("The project is not a Git repository")?;
        let suffix = if self.id.is_empty() {
            // Before ids: in `worktrees/<repository's folder>/<thread id>`.
            let thread: u64 = self.path.file_name().and_then(|n| n.to_str()).and_then(|n| n.parse().ok()).ok_or_else(invalid)?;
            if self.path != crate::paths::worktree_dir(&repo, thread) {
                return Err(invalid());
            }
            (thread % 1_000_000).to_string()
        } else {
            let well_formed = self.id.strip_prefix(&format!("{}_", crate::ids::WORKTREE)).is_some_and(|hex| {
                hex.len() == 32 && hex.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            });
            if !well_formed {
                return Err(invalid());
            }
            if self.path == crate::paths::worktree_checkout(&self.id, &repo) {
                self.id[self.id.len() - BRANCH_SUFFIX..].to_string()
            } else {
                // When an existing checkout gains an id, keep its old path and branch.
                let thread = self.path.file_name().and_then(|n| n.to_str()).and_then(|n| n.parse::<u64>().ok()).ok_or_else(invalid)?;
                if self.path != crate::paths::worktree_dir(&repo, thread) {
                    return Err(invalid());
                }
                (thread % 1_000_000).to_string()
            }
        };
        let managed_branch = self.branch.strip_prefix("codeany/").is_some_and(|name| {
            name.ends_with(&format!("-{suffix}")) && name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        });
        if self.repo != repo || !managed_branch {
            return Err(invalid());
        }
        Ok(())
    }

    /// Whether `other` is this worktree: the same id, or the same folder.
    pub fn same(&self, other: &Worktree) -> bool {
        (!self.id.is_empty() && self.id == other.id) || self.path == other.path
    }

    pub fn prepare(&self, base: Option<&str>) -> Result<(), String> {
        let _checkout = WORKTREE_LOCK.lock().unwrap();
        if !self.path.exists() {
            crate::git::add_worktree(&self.repo, &self.path, &self.branch, base)
                .map_err(|err| format!("Cannot create the worktree: {err}"))?;
        }
        Ok(())
    }

    pub fn cleanup(&self) {
        let _checkout = WORKTREE_LOCK.lock().unwrap();
        if let Err(err) = crate::git::remove_worktree(&self.repo, &self.path, &self.branch) {
            eprintln!("codeany: kept worktree {} ({}): {err}", self.path.display(), self.branch);
        }
    }

    /// The folder in the worktree that matches `project` in the main checkout.
    pub fn dir_for(&self, project: &Path) -> PathBuf {
        if let Ok(relative) = project.strip_prefix(&self.repo) {
            return self.path.join(relative);
        }
        // Git returns a physical checkout path even when the project was
        // opened through a symlink.
        if let (Ok(project), Ok(repo)) = (project.canonicalize(), self.repo.canonicalize())
            && let Ok(relative) = project.strip_prefix(&repo)
        {
            return self.path.join(relative);
        }
        self.path.clone()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Thread {
    pub id: u64,
    /// Stable identity for replaying a create after a lost acknowledgement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_key: Option<String>,
    pub title: String,
    /// The folder the agent works in, on `machine`.
    pub project: Option<PathBuf>,
    /// The nex device the agent runs on; `None` is this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// That device's name when the thread started, for while it is offline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_name: Option<String>,
    /// Optional separate device that runs the coding agent while `project` /
    /// `worktree` / git / terminal stay on `machine` ("Split Execution").
    /// `None` means the agent runs on the same device as `machine`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_machine: Option<String>,
    /// Display name of `agent_machine` for offline display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_machine_name: Option<String>,
    /// The workspace it belongs to; `None`: its device's first workspace
    /// (threads from before workspaces).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub agent: String,
    pub access: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// Each agent's own conversation id, to resume it in a fresh agl session.
    #[serde(default)]
    pub native_ids: HashMap<String, String>,
    /// The prompt that reset this thread. Its agents open new SDK sessions
    /// without disturbing any others that still have background work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_epoch: Option<String>,
    /// How many items each agent has seen; a handoff sends it the rest.
    #[serde(default)]
    pub seen: HashMap<String, usize>,
    /// The worktree the agent works in instead of `project` itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<Worktree>,
    /// The starting branch for a new worktree or a pending project checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_branch: Option<String>,
    /// Done with: kept, but listed apart.
    #[serde(default)]
    pub settled: bool,
    /// When the thread was archived (Unix seconds), for ordering and future cleanup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled_at: Option<u64>,
    /// Set when the user manually unarchives a thread so auto-archive will not
    /// immediately re-archive it; cleared on the next message.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_archive_exempt: bool,
    /// The scheduled task that started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// How large the agent's context was after its last turn, as it
    /// reported: what the next message sends again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextUsage>,
    /// The bot it is a chat with (or, with `member_of`, works for in a group).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
    /// A chat of bots, a group's or a bot's private one: it runs no agent
    /// itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<crate::bots::Chat>,
    /// The group chat whose bot `bot` works here, out of sight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_of: Option<u64>,
    pub items: Vec<ChatItem>,
    /// When the thread was created (Unix seconds), kept fixed so sidebar order
    /// never jumps while conversations update or run in parallel.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub created_at: u64,
    pub updated_at: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// The tokens in an agent's context window, and the window's size when known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<u64>,
    /// Prompt cache TTL in seconds as reported by the provider (e.g. Claude's
    /// 3600s for 1h ephemeral cache or 300s for 5m ephemeral cache).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl_secs: Option<u64>,
}

fn claude_cache_ttl_secs(usage: &serde_json::Value, last: &serde_json::Value) -> Option<u64> {
    let from = |node: &serde_json::Value| {
        let cc = &node["cache_creation"];
        if cc["ephemeral_1h_input_tokens"].as_u64().unwrap_or(0) > 0 {
            Some(60 * 60)
        } else if cc["ephemeral_5m_input_tokens"].as_u64().unwrap_or(0) > 0 {
            Some(5 * 60)
        } else {
            None
        }
    };
    from(last).or_else(|| from(&usage["usage"]))
}

impl ContextUsage {
    /// Read a turn's `usage` as agl passes it on. Claude Code sums the
    /// turn's requests in `usage` but keeps its last one in
    /// `usage.iterations`; Codex reports the last request in
    /// `last`; ACP agents report `used` and `size`.
    pub fn from_turn(usage: &serde_json::Value) -> Option<Self> {
        let n = |v: &serde_json::Value, key: &str| v[key].as_u64().unwrap_or(0);
        // Claude Code
        if let Some(last) = usage["usage"]["iterations"].as_array().and_then(|i| i.last()) {
            let tokens = n(last, "input_tokens")
                + n(last, "cache_read_input_tokens")
                + n(last, "cache_creation_input_tokens")
                + n(last, "output_tokens");
            let window = usage["model_usage"]
                .as_object()
                .and_then(|models| models.values().filter_map(|m| m["contextWindow"].as_u64()).max());
            let cache_ttl_secs = claude_cache_ttl_secs(usage, last);
            return (tokens > 0).then_some(Self { tokens, window, cache_ttl_secs });
        }
        // Codex: input already counts the cached part.
        if let Some(last) = usage.get("last").filter(|l| l.is_object()) {
            let tokens = last["totalTokens"]
                .as_u64()
                .unwrap_or_else(|| n(last, "inputTokens") + n(last, "outputTokens"));
            let window = usage["modelContextWindow"].as_u64();
            return (tokens > 0).then_some(Self { tokens, window, cache_ttl_secs: None });
        }
        // ACP `usage_update`
        if let Some(used) = usage["used"].as_u64() {
            return (used > 0).then_some(Self {
                tokens: used,
                window: usage["size"].as_u64(),
                cache_ttl_secs: None,
            });
        }
        None
    }
}

/// The tokens one turn took, as its agent reported them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnUsage {
    /// Input sent past the cache: paid in full.
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    /// Input read from the cache.
    #[serde(default)]
    pub cache_read: u64,
    /// Input written to the cache; `None` when the agent does not say (Codex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    /// The model requests the turn made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests: Option<u64>,
    /// The context after the turn: what the next one sends again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u64>,
    /// Codex counts a whole session: its totals after this turn (input,
    /// cached, output), to tell the next turn's share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<[u64; 3]>,
}

impl TurnUsage {
    /// Read a turn's `usage` as agl passes it on; `previous` is the last
    /// turn's, for agents that count the whole session (Codex).
    pub fn from_turn(usage: &serde_json::Value, previous: Option<&TurnUsage>) -> Option<Self> {
        let n = |v: &serde_json::Value, key: &str| v[key].as_u64().unwrap_or(0);
        let context = ContextUsage::from_turn(usage).map(|c| c.tokens);
        // Claude Code: the turn's requests summed.
        let claude = &usage["usage"];
        if claude.is_object() {
            let turn = Self {
                input: n(claude, "input_tokens"),
                output: n(claude, "output_tokens"),
                cache_read: n(claude, "cache_read_input_tokens"),
                cache_write: Some(n(claude, "cache_creation_input_tokens")),
                requests: usage["num_turns"].as_u64(),
                context,
                session: None,
            };
            return (turn.total_input() + turn.output > 0).then_some(turn);
        }
        // Codex: the session so far; this turn is what it added.
        let total = &usage["total"];
        if total.is_object() {
            let now = [n(total, "inputTokens"), n(total, "cachedInputTokens"), n(total, "outputTokens")];
            let before = previous.and_then(|p| p.session).filter(|b| b.iter().zip(&now).all(|(b, n)| b <= n));
            let [input, cached, output] = match before {
                Some(b) => [now[0] - b[0], now[1] - b[1], now[2] - b[2]],
                // A new session (or the first turn) starts from nothing.
                None => now,
            };
            let turn = Self {
                input: input.saturating_sub(cached),
                output,
                cache_read: cached.min(input),
                cache_write: None,
                requests: None,
                context,
                session: Some(now),
            };
            return (input + output > 0).then_some(turn);
        }
        None
    }

    /// All the input the turn sent, cached or not.
    pub fn total_input(&self) -> u64 {
        self.input + self.cache_read + self.cache_write.unwrap_or(0)
    }

    /// The share of the input read from the cache.
    pub fn hit_rate(&self) -> Option<f64> {
        let total = self.total_input();
        (total > 0).then(|| self.cache_read as f64 / total as f64)
    }
}

/// Why a turn's agent could not use the cache the turn before left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheMiss {
    /// It expired: the turn started this long after the last one ended.
    Expired { idle: u64 },
    /// The thread moved to another agent or model.
    Switched,
    /// Some other reason (an eviction, a shorter cache, a compaction);
    /// `idle` as for `Expired`, when known.
    Missed { idle: Option<u64> },
}

/// A context smaller than this is cheap to send again: no warning.
const MISS_MIN_CONTEXT: u64 = 20_000;

/// Look back only as far as the last explicit reset of all native sessions.
fn since_fresh_prompt(items: &[ChatItem]) -> impl Iterator<Item = (usize, &ChatItem)> {
    items.iter().enumerate().rev().take_while(|(_, item)| !matches!(item, ChatItem::User(message) if message.fresh))
}

/// Whether the turn ending at item `end` sent the conversation again
/// instead of reading it from the cache; how much it sent, and why.
pub fn cache_miss(items: &[ChatItem], end: usize) -> Option<(u64, CacheMiss)> {
    let ChatItem::TurnEnd { ms, at, usage: Some(usage) } = items.get(end)? else { return None };
    // The turn before, and what it left in the context.
    let (before, prev_at, prev_context) = since_fresh_prompt(&items[..end]).find_map(|(ix, item)| match item {
        ChatItem::TurnEnd { at, usage, .. } => Some((ix, *at, usage.and_then(|u| u.context))),
        _ => None,
    })?;
    let prev_context = prev_context.filter(|c| *c >= MISS_MIN_CONTEXT)?;
    let sent = match usage.cache_write {
        // Claude: the context written to the cache again.
        Some(written) => (written * 10 >= prev_context * 6).then_some(written)?,
        // Codex: little of it read from the cache.
        None => (usage.cache_read * 10 < prev_context * 3).then_some(usage.input)?,
    };
    let switched = items[before..end].iter().any(|item| matches!(item, ChatItem::Handoff { .. }));
    let started = at.map(|at| at.saturating_sub(ms.unwrap_or(0) / 1000));
    let idle = prev_at.zip(started).map(|(prev, start)| start.saturating_sub(prev));
    let why = match idle {
        Some(idle) if idle >= CACHE_TTL_SECS => CacheMiss::Expired { idle },
        _ if switched => CacheMiss::Switched,
        idle => CacheMiss::Missed { idle },
    };
    Some((sent, why))
}

/// A token count in a few characters: 950, 12.5k, 222k, 1M.
pub fn format_tokens(n: u64) -> String {
    let short = |value: f64, unit: &str| {
        let text = if value < 10.0 { format!("{value:.1}") } else { format!("{value:.0}") };
        format!("{}{unit}", text.trim_end_matches(".0"))
    };
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => short(n as f64 / 1_000.0, "k"),
        _ => short(n as f64 / 1_000_000.0, "M"),
    }
}

/// After this long without a turn an agent's prompt cache has expired (Claude
/// Code keeps it for an hour on subscriptions, 5m on API keys), so the next
/// message pays for the whole context again.
pub const CACHE_TTL_SECS: u64 = 60 * 60;
/// Context size above which idle compaction applies (matches Claude Code / T3 Code 200k).
pub const LARGE_CONTEXT_TOKENS: u64 = 200_000;
/// How early before prompt cache expiry proactive background compaction runs.
pub const IDLE_COMPACTION_LEAD_SECS: u64 = 120;
/// Default number of inactive days before a sidebar thread auto-archives (matches T3 Code).
pub const DEFAULT_AUTO_ARCHIVE_DAYS: Option<u16> = Some(3);
/// Preset choices offered in Settings → General for auto-archiving inactive threads.
pub const AUTO_ARCHIVE_PRESETS: &[Option<u16>] = &[None, Some(3), Some(7), Some(14), Some(30)];

/// When to compact an idle Claude thread over 200k tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdleCompaction {
    /// When returning to a thread whose prompt cache has expired, pre-select a
    /// Compact chip beside Send so the next message runs `/compact` first.
    #[default]
    OnReturn,
    /// Proactively run `/compact` ~2 minutes before the prompt cache expires,
    /// while the context is still warm in cache. Falls back to `OnReturn` if
    /// the cache already expired while the app was closed.
    BeforeCacheExpires,
    /// Never suggest or run automatic idle compaction.
    Off,
}

impl IdleCompaction {
    pub const ALL: [Self; 3] = [Self::OnReturn, Self::BeforeCacheExpires, Self::Off];

    pub fn label(self) -> &'static str {
        match self {
            Self::OnReturn => "When you return",
            Self::BeforeCacheExpires => "Before cache expires",
            Self::Off => "Never",
        }
    }
}

/// Transcripts handed to another agent keep at most this many characters.
const MAX_HANDOFF_CHARS: usize = 60_000;

impl Thread {
    pub fn new(project: Option<PathBuf>, agent: String, access: String) -> Self {
        // Integers up to 2^53-1 round-trip through phone/JS clients. Separate
        // CLI processes can now create threads in the same millisecond.
        let key = uuid::Uuid::new_v4();
        Self {
            id: key.as_u128() as u64 & ((1 << 53) - 1),
            creation_key: Some(key.to_string()),
            title: "New thread".into(),
            project,
            machine: None,
            machine_name: None,
            agent_machine: None,
            agent_machine_name: None,
            workspace: None,
            agent,
            access,
            model: None,
            effort: None,
            native_ids: HashMap::new(),
            session_epoch: None,
            seen: HashMap::new(),
            worktree: None,
            start_branch: None,
            settled: false,
            settled_at: None,
            auto_archive_exempt: false,
            task: None,
            context: None,
            bot: None,
            group: None,
            member_of: None,
            items: Vec::new(),
            created_at: now_secs(),
            updated_at: now_secs(),
        }
    }

    /// The folder of its own a thread with no project works in, under
    /// `threads`. A bot's thread works in its chat's instead
    /// ([`Thread::chat_workspace`]).
    pub fn own_dir(&self) -> PathBuf {
        crate::paths::thread_dir(self.id)
    }

    /// Where the bots of this chat (a bot's private chat, or a group chat)
    /// work: the folder chosen for it, else a workspace of its own, a
    /// private chat's in its bot's folder and a group's in the group's.
    pub fn chat_workspace(&self) -> Option<PathBuf> {
        let group = self.group.as_ref()?;
        Some(group.folder.clone().unwrap_or_else(|| match (&self.bot, &group.group) {
            (Some(bot), _) => crate::paths::bot_dir(bot).join("workspace"),
            (None, Some(id)) => crate::paths::group_dir(id).join("workspace"),
            // A group's chat from before groups had ids, not yet given one.
            (None, None) => crate::paths::thread_dir(self.id),
        }))
    }

    /// A bot's private chat, a group chat, or a bot's work in one: listed
    /// under Bots, apart from projects and chats, and kept on this device.
    pub fn is_bot_space(&self) -> bool {
        self.bot.is_some() || self.group.is_some() || self.member_of.is_some()
    }

    /// A bot's private chat: the one the user sees (a group of one, whose
    /// topics are hidden threads), or, before topics, a thread of its own.
    pub fn is_bot_chat(&self) -> bool {
        self.bot.is_some() && self.member_of.is_none()
    }

    /// A group chat of several bots.
    pub fn is_group_chat(&self) -> bool {
        self.group.is_some() && self.bot.is_none()
    }

    /// Whether the desktop can open this conversation. Member threads supply inline work.
    pub fn can_open_chat(&self) -> bool {
        self.member_of.is_none() && (cfg!(feature = "bot-groups") || !self.is_group_chat())
    }

    /// When the last turn ended, if one has.
    pub fn last_turn_at(&self) -> Option<u64> {
        self.items.iter().rev().find_map(|item| match item {
            ChatItem::TurnEnd { at, .. } => Some(*at),
            _ => None,
        })?
    }

    /// Most recent recorded activity timestamp (Unix seconds).
    pub fn last_activity_at(&self) -> u64 {
        self.updated_at.max(self.last_turn_at().unwrap_or(0))
    }

    /// Stable creation timestamp (Unix seconds) used for fixed sidebar ordering.
    /// Legacy threads without a persisted `created_at` fall back to their
    /// earliest recorded turn timestamp or `updated_at`.
    pub fn effective_created_at(&self) -> u64 {
        if self.created_at > 0 {
            return self.created_at;
        }
        self.items
            .iter()
            .find_map(|item| match item {
                ChatItem::TurnEnd { at: Some(at), .. } => Some(*at),
                _ => None,
            })
            .unwrap_or(self.updated_at)
    }

    /// Manually archive or unarchive this thread. Unarchiving marks it exempt
    /// from auto-archive until its next message so it is not immediately swept
    /// back into Archived.
    pub fn mark_settled(&mut self, settled: bool, now: u64) {
        self.settled = settled;
        self.settled_at = settled.then_some(now);
        self.auto_archive_exempt = !settled;
    }

    /// Bring an archived or exempt thread back into normal active lifecycle
    /// when a new message is sent; returns `true` if it was archived.
    pub fn resume_from_message(&mut self) -> bool {
        let was_settled = self.settled;
        self.settled = false;
        self.settled_at = None;
        self.auto_archive_exempt = false;
        was_settled
    }

    /// Whether the thread is waiting on an unanswered permission approval or question.
    pub fn has_pending_approval(&self) -> bool {
        self.items.iter().rev().any(|item| {
            matches!(
                item,
                ChatItem::Approval { decision: None, .. } | ChatItem::Question { resolved_by: None, .. }
            )
        })
    }

    /// Whether this thread's agent supports `/compact` idle compaction (Claude).
    pub fn supports_compaction(&self) -> bool {
        crate::agl_bridge::agent_protocol(&self.agent) == Some(agl::agents::Protocol::Claude)
            || self.agent == "claude"
    }

    /// Whether the latest user message in this thread was already `/compact`.
    pub fn last_user_was_compact(&self) -> bool {
        self.items
            .iter()
            .rev()
            .find_map(|item| match item {
                ChatItem::User(msg) => Some(msg.text.trim().eq_ignore_ascii_case("/compact")),
                _ => None,
            })
            .unwrap_or(false)
    }

    /// Unix timestamp (seconds) when the current prompt cache expires.
    pub fn cache_expires_at(&self) -> Option<u64> {
        let context = self.context?;
        let ttl = context.cache_ttl_secs.unwrap_or(CACHE_TTL_SECS);
        Some(self.last_turn_at()?.saturating_add(ttl))
    }

    /// The context the next message would send uncached, when it is large:
    /// the agent last answered longer ago than its cache lasts.
    pub fn stale_large_context(&self, now: u64) -> Option<u64> {
        let context = self.context?;
        if context.tokens < LARGE_CONTEXT_TOKENS || self.last_user_was_compact() {
            return None;
        }
        (now >= self.cache_expires_at()?).then_some(context.tokens)
    }

    /// Whether a warm large Claude thread is inside its proactive compaction
    /// window (`[expires_at - IDLE_COMPACTION_LEAD_SECS, expires_at)`).
    pub fn idle_compaction_due(&self, now: u64) -> bool {
        if !self.supports_compaction() || self.last_user_was_compact() {
            return false;
        }
        let Some(context) = self.context else { return false };
        if context.tokens < LARGE_CONTEXT_TOKENS {
            return false;
        }
        let Some(expires_at) = self.cache_expires_at() else { return false };
        let start = expires_at.saturating_sub(IDLE_COMPACTION_LEAD_SECS);
        now >= start && now < expires_at
    }

    /// Where the agent works: its worktree, the project, or for a local thread without
    /// one, its own folder under `~/.codeany/threads` (a bot's, its chat's
    /// workspace: `chat` is the chat it works for). A remote thread
    /// without a folder lets the remote agl pick.
    pub fn cwd(&self, chat: Option<&Thread>) -> Option<PathBuf> {
        if let Some(project) = &self.project {
            return Some(match &self.worktree {
                Some(worktree) if self.machine.is_none() => worktree.dir_for(project),
                Some(_) => return None, // The owning device resolves this path.
                None => project.clone(),
            });
        }
        if self.machine.is_some() {
            return None;
        }
        let dir = match chat.filter(|_| self.member_of.is_some()).and_then(Thread::chat_workspace) {
            Some(dir) => dir,
            None => self.own_dir(),
        };
        match std::fs::create_dir_all(&dir) {
            Ok(()) => Some(dir),
            Err(err) => {
                eprintln!("codeany: cannot create {}: {err}", dir.display());
                None
            }
        }
    }

    /// Everything but the transcript, without copying it: what another
    /// device is told about the thread besides its items.
    pub fn meta_clone(&self) -> Thread {
        Thread {
            id: self.id,
            creation_key: self.creation_key.clone(),
            title: self.title.clone(),
            project: self.project.clone(),
            machine: self.machine.clone(),
            machine_name: self.machine_name.clone(),
            agent_machine: self.agent_machine.clone(),
            agent_machine_name: self.agent_machine_name.clone(),
            workspace: self.workspace.clone(),
            agent: self.agent.clone(),
            access: self.access.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            native_ids: self.native_ids.clone(),
            session_epoch: self.session_epoch.clone(),
            seen: self.seen.clone(),
            worktree: self.worktree.clone(),
            start_branch: self.start_branch.clone(),
            settled: self.settled,
            settled_at: self.settled_at,
            auto_archive_exempt: self.auto_archive_exempt,
            task: self.task.clone(),
            context: self.context,
            bot: self.bot.clone(),
            member_of: self.member_of,
            group: self.group.clone(),
            items: Vec::new(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }

    /// The device where this thread's agent runs, from this device's point of
    /// view (`None` = this device). Falls back to `machine` when `agent_machine`
    /// is unset.
    pub fn effective_agent_machine(&self) -> Option<String> {
        match &self.agent_machine {
            Some(id) if crate::remote::is_self_id(id) => None,
            Some(id) => Some(id.clone()),
            None => self.machine.clone(),
        }
    }

    /// Whether this thread runs its agent on a different device than the
    /// machine holding its project directory.
    pub fn is_split_execution(&self) -> bool {
        self.effective_agent_machine() != self.machine
    }

    /// Storage key in `native_ids` and `seen` for the active `(agent, agent_machine)`.
    pub fn native_session_key(&self) -> String {
        match &self.agent_machine {
            Some(machine) => format!("{}@{machine}", self.agent),
            None => self.agent.clone(),
        }
    }

    pub fn session_name(&self, fresh_turn: Option<&str>) -> String {
        match fresh_turn.or(self.session_epoch.as_deref()) {
            Some(epoch) => format!("codeany:{}:{}:{}", self.id, self.agent, epoch),
            None => format!("codeany:{}:{}", self.id, self.agent),
        }
    }

    /// Switch to another agent or model, marking the point in the transcript.
    pub fn switch(&mut self, agent: String, model: Option<String>, from_label: String, to_label: String) {
        let current_machine = self.agent_machine.clone();
        let current_machine_name = self.agent_machine_name.clone();
        self.switch_runtime(agent, model, current_machine, current_machine_name, from_label, to_label);
    }

    /// Switch agent, model, and/or runner device (`agent_machine`).
    pub fn switch_runtime(
        &mut self,
        agent: String,
        model: Option<String>,
        agent_machine: Option<String>,
        agent_machine_name: Option<String>,
        from_label: String,
        to_label: String,
    ) {
        let same_machine = agent_machine == self.agent_machine;
        if agent == self.agent && model == self.model && same_machine {
            if agent_machine_name.is_some() {
                self.agent_machine_name = agent_machine_name;
            }
            return;
        }
        if !self.items.is_empty() {
            self.items.push(ChatItem::Handoff {
                from_agent: self.agent.clone(),
                from_label,
                to_agent: agent.clone(),
                to_label,
            });
        }
        if agent != self.agent || !same_machine {
            // Efforts and context belong to the previous agent/runner session.
            self.effort = None;
            self.context = None;
        }
        self.agent = agent;
        self.model = model;
        self.agent_machine = agent_machine;
        self.agent_machine_name = agent_machine_name;
    }

    /// The part of the conversation the current agent has not seen, as a
    /// transcript to prepend to its next prompt.
    pub fn handoff_context(&self) -> Option<String> {
        let key = self.native_session_key();
        let seen = self.seen.get(&key).copied().unwrap_or(0).min(self.items.len());
        let unseen = &self.items[seen..];
        let start = unseen.iter().rposition(|item| matches!(item, ChatItem::User(message) if message.fresh)).unwrap_or(0);
        let mut lines = Vec::new();
        for item in &unseen[start..] {
            match item {
                ChatItem::User(message) => lines.push(format!("User: {}", message.prompt())),
                ChatItem::Assistant(text) => lines.push(format!("Assistant: {text}")),
                ChatItem::Tool {
                    title,
                    detail,
                    status,
                    ..
                } => lines.push(format!(
                    "[tool {title}{}{}]",
                    detail.as_ref().map(|d| format!(": {}", d.lines().next().unwrap_or(""))).unwrap_or_default(),
                    if *status == ToolStatus::Failed { " (failed)" } else { "" }
                )),
                ChatItem::Handoff { to_label, .. } => lines.push(format!("[switched to {to_label}]")),
                _ => {}
            }
        }
        if !lines.iter().any(|l| l.starts_with("User:") || l.starts_with("Assistant:")) {
            return None;
        }
        let mut transcript = lines.join("\n\n");
        if transcript.len() > MAX_HANDOFF_CHARS {
            let mut cut = transcript.len() - MAX_HANDOFF_CHARS;
            while !transcript.is_char_boundary(cut) {
                cut += 1;
            }
            transcript = format!("…\n{}", &transcript[cut..]);
        }
        Some(format!(
            "Context handoff: this conversation was carried on with another coding agent. \
             Below is what happened since you last took part, for context; continue from it.\n\
             <transcript>\n{transcript}\n</transcript>\n\n"
        ))
    }

    /// Each agent resumes its own native conversation after a handoff. A
    /// model switch within that conversation keeps its cumulative counters.
    fn previous_session_usage(&self) -> Option<&TurnUsage> {
        let mut agent = self.agent.as_str();
        since_fresh_prompt(&self.items).find_map(|(_, item)| match item {
            ChatItem::Handoff { from_agent, .. } => {
                agent = from_agent;
                None
            }
            ChatItem::TurnEnd { usage: Some(u), .. } if agent == self.agent && u.session.is_some() => Some(u),
            _ => None,
        })
    }

    /// Fold one agl event into the transcript.
    pub fn apply(&mut self, event: AgentEvent) {
        self.updated_at = now_secs();
        match event {
            // CodeAny adds the user's message itself, without the handoff context.
            AgentEvent::UserMessage { .. } => {}
            AgentEvent::TextDelta { text, .. } => match self.items.last_mut() {
                Some(ChatItem::Assistant(existing)) => existing.push_str(&text),
                _ => self.items.push(ChatItem::Assistant(text)),
            },
            AgentEvent::Reasoning { text } => match self.items.last_mut() {
                Some(ChatItem::Thinking(existing)) => existing.push_str(&text),
                _ => self.items.push(ChatItem::Thinking(text)),
            },
            AgentEvent::ToolStart {
                call_id,
                name,
                input,
            } => {
                let (title, detail, path) = describe_tool(&name, &input);
                let code = is_cua(&name, &input)
                    .then(|| input["code"].as_str().map(String::from))
                    .flatten();
                self.items.push(ChatItem::Tool {
                    id: call_id,
                    title,
                    detail,
                    path,
                    output: None,
                    status: ToolStatus::Running,
                    code,
                    images: Vec::new(),
                });
            }
            AgentEvent::ToolEnd {
                call_id,
                ok,
                output: end_output,
                images: end_images,
            } => {
                let thread_id = self.id;
                let local = self.machine.is_none();
                let tool = self.items.iter_mut().rev().find_map(|item| match item {
                    ChatItem::Tool {
                        id,
                        output,
                        status,
                        images,
                        ..
                    } if *id == call_id => Some((output, status, images)),
                    _ => None,
                });
                if let Some((output, status, images)) = tool {
                    *status = if ok { ToolStatus::Done } else { ToolStatus::Failed };
                    *images = end_images
                        .iter()
                        .enumerate()
                        .filter_map(|(ix, image)| save_image(thread_id, &call_id, ix, image))
                        .collect();
                    // An image too big to send inline (agl's limit is 4 MB of
                    // base64) is still on disk where the tool saved it, and
                    // the output names it (Codex's image generation does).
                    if images.is_empty() && local && end_images.iter().any(|image| image.omitted) {
                        let saved = PathBuf::from(end_output.trim());
                        if saved.is_absolute() && is_image_path(&saved) && saved.is_file() {
                            images.push(saved);
                        }
                    }
                    *output = (!end_output.is_empty()).then_some(end_output);
                }
            }
            AgentEvent::PermissionRequest {
                request_id,
                tool,
                title,
                input,
                options,
                ..
            } => {
                let (verb, detail, _) = describe_tool(&tool, &input);
                let title = if title.is_empty() { verb } else { title };
                self.items.push(ChatItem::Approval {
                    request_id,
                    title,
                    detail,
                    options,
                    decision: None,
                });
            }
            AgentEvent::PermissionResolved {
                request_id: resolved,
                decision: answer,
                ..
            } => {
                for item in self.items.iter_mut().rev() {
                    if let ChatItem::Approval {
                        request_id,
                        decision,
                        ..
                    } = item
                    {
                        if *request_id == resolved {
                            *decision = Some(answer);
                            break;
                        }
                    }
                }
            }
            AgentEvent::QuestionRequest {
                request_id,
                questions,
                ..
            } => {
                self.items.push(ChatItem::Question {
                    request_id,
                    questions,
                    answers: None,
                    resolved_by: None,
                });
            }
            AgentEvent::QuestionResolved {
                request_id: resolved,
                answers: raw_answers,
                by,
            } => {
                let parsed: HashMap<String, Vec<String>> = raw_answers
                    .as_object()
                    .map(|obj| {
                        obj.iter()
                            .map(|(k, v)| {
                                let vals = match v {
                                    serde_json::Value::String(s) => vec![s.clone()],
                                    serde_json::Value::Array(arr) => arr
                                        .iter()
                                        .filter_map(|x| x.as_str().map(String::from))
                                        .collect(),
                                    _ => Vec::new(),
                                };
                                (k.clone(), vals)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                for item in self.items.iter_mut().rev() {
                    if let ChatItem::Question {
                        request_id,
                        answers,
                        resolved_by,
                        ..
                    } = item
                        && *request_id == resolved
                    {
                        if !parsed.is_empty() {
                            *answers = Some(parsed);
                        }
                        *resolved_by = Some(by);
                        break;
                    }
                }
            }
            AgentEvent::Plan { entries } => {
                let entries: Vec<PlanEntry> = entries
                    .as_array()
                    .map(|entries| {
                        entries
                            .iter()
                            .filter_map(|e| {
                                Some(PlanEntry {
                                    content: e["content"].as_str()?.to_string(),
                                    status: e["status"].as_str().unwrap_or("pending").to_string(),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                // One plan per turn, updated in place.
                let turn_start = self
                    .items
                    .iter()
                    .rposition(|item| matches!(item, ChatItem::User(_)))
                    .unwrap_or(0);
                match self.items[turn_start..]
                    .iter_mut()
                    .find(|item| matches!(item, ChatItem::Plan(_)))
                {
                    Some(ChatItem::Plan(existing)) => *existing = entries,
                    _ => self.items.push(ChatItem::Plan(entries)),
                }
            }
            AgentEvent::Info { native_id, .. } => {
                if let Some(id) = native_id {
                    let key = self.native_session_key();
                    self.native_ids.insert(key, id);
                }
            }
            AgentEvent::TurnEnded {
                outcome,
                error,
                timing,
                usage,
                ..
            } => {
                self.finish_running_tools();
                if let Some(context) = usage.as_ref().and_then(ContextUsage::from_turn) {
                    self.context = Some(context);
                }
                match outcome.as_str() {
                    "completed" => {
                        // Some agents (OMP over ACP) report a provider's
                        // refusal as the answer and end the turn normally.
                        if let Some(ChatItem::Assistant(text)) = self.items.last()
                            && let Some(message) = provider_error(text)
                        {
                            *self.items.last_mut().unwrap() = ChatItem::Error(message);
                        }
                    }
                    "aborted" => self.items.push(ChatItem::Error("Interrupted".into())),
                    _ => self.items.push(ChatItem::Error(
                        error.unwrap_or_else(|| "The turn failed".into()),
                    )),
                }
                let ms = timing.as_ref().and_then(|t| t["total_ms"].as_u64());
                let usage = usage.as_ref().and_then(|u| {
                    let previous = if u["total"].is_object() { self.previous_session_usage() } else { None };
                    TurnUsage::from_turn(u, previous)
                });
                self.items.push(ChatItem::TurnEnd {
                    ms,
                    at: Some(now_secs()),
                    usage,
                });
                let key = self.native_session_key();
                self.seen.insert(key, self.items.len());
            }
            AgentEvent::Error { message } => self.items.push(ChatItem::Error(message)),
            _ => {}
        }
    }

    /// Tools still running when a turn ends will never report back.
    pub fn finish_running_tools(&mut self) {
        for item in &mut self.items {
            if let ChatItem::Tool { status, .. } = item {
                if *status == ToolStatus::Running {
                    *status = ToolStatus::Done;
                }
            }
        }
    }
}

/// A Codex computer-use or browser-use call: JavaScript run by `cua_repl`.
fn is_cua(name: &str, input: &Value) -> bool {
    name.contains("cua_repl") || (name.ends_with(".js") && input["code"].is_string())
}

pub fn images_dir() -> Option<PathBuf> {
    Some(crate::paths::images())
}

/// Write a tool image to disk, so the transcript only keeps its path.
fn save_image(thread_id: u64, call_id: &str, ix: usize, image: &ToolImage) -> Option<PathBuf> {
    if image.omitted {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(image.data.as_bytes())
        .ok()?;
    let ext = match image.mime_type.as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    };
    let call: String = call_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(48)
        .collect();
    let dir = images_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{thread_id}-{call}-{ix}.{ext}"));
    std::fs::write(&path, bytes).ok()?;
    Some(path)
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// Heuristic for raw shell commands placed directly in an ACP tool call title
/// (e.g. `rg -n "secondary" src/style.rs`) when structured input is absent.
pub fn looks_like_shell_command(text: &str) -> bool {
    let first_line = text.lines().next().unwrap_or("").trim();
    if first_line.is_empty() || !first_line.contains(char::is_whitespace) {
        return false;
    }
    let seg = first_line
        .split("&&")
        .next()
        .unwrap_or(first_line)
        .split(&['|', ';'][..])
        .next()
        .unwrap_or(first_line)
        .trim();
    let mut tokens = seg.split_whitespace();
    let mut cmd = tokens.next().unwrap_or("");
    while cmd.contains('=') && !cmd.starts_with('-') {
        cmd = tokens.next().unwrap_or("");
    }
    let bin = std::path::Path::new(cmd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(cmd);
    matches!(
        bin,
        "rg" | "git" | "cargo" | "npm" | "npx" | "pnpm" | "yarn" | "bun"
            | "python" | "python3" | "pip" | "uv" | "node" | "deno" | "go"
            | "rustc" | "rustup" | "make" | "cmake" | "sh" | "bash" | "zsh"
            | "ls" | "cat" | "head" | "tail" | "wc" | "find" | "grep" | "egrep"
            | "sed" | "awk" | "cut" | "sort" | "uniq" | "tr" | "xargs" | "echo"
            | "printf" | "pwd" | "cd" | "mkdir" | "rm" | "cp" | "mv" | "touch"
            | "chmod" | "chown" | "ln" | "stat" | "file" | "which" | "env"
            | "ps" | "kill" | "lsof" | "curl" | "wget" | "ssh" | "scp" | "tar"
            | "zip" | "unzip" | "diff" | "patch" | "jq" | "sqlite3" | "xcrun"
            | "xcodebuild" | "swift" | "brew" | "docker" | "kubectl" | "gh"
            | "codeany"
    )
}

/// A short title, detail and file path for a tool call from its name and input.
pub(crate) fn describe_tool(name: &str, input: &Value) -> (String, Option<String>, Option<PathBuf>) {
    if is_cua(name, input) {
        let code = input["code"].as_str().unwrap_or_default();
        let kind = if code.contains("Browser") || code.contains("browser") || code.contains("Tab") {
            "Browser"
        } else {
            "Computer"
        };
        let detail = str_field(input, "title")
            .map(String::from)
            .or_else(|| code.lines().next().map(String::from));
        return (kind.to_string(), detail, None);
    }
    let bare_tail = name
        .trim()
        .rsplit("__")
        .next()
        .unwrap_or(name)
        .rsplit(':')
        .next()
        .unwrap_or(name)
        .rsplit('/')
        .next()
        .unwrap_or(name)
        .trim();
    let bare_name = bare_tail
        .strip_prefix("mcp_codeany_automation_")
        .or_else(|| bare_tail.strip_prefix("mcp_codeany_tasks_"))
        .or_else(|| bare_tail.strip_prefix("mcp_codeany_workspace_"))
        .or_else(|| bare_tail.strip_prefix("codeany_automation_"))
        .or_else(|| bare_tail.strip_prefix("codeany_tasks_"))
        .or_else(|| bare_tail.strip_prefix("codeany_workspace_"))
        .unwrap_or(bare_tail);
    if bare_name == "codeany_browser" || bare_name.starts_with("browser_") {
        let action = str_field(input, "action")
            .unwrap_or_else(|| bare_name.strip_prefix("browser_").unwrap_or("browser"));
        let target = str_field(input, "url")
            .or_else(|| str_field(input, "text"))
            .or_else(|| str_field(input, "key"))
            .map(|s| format!("{action} {s}"))
            .unwrap_or_else(|| action.to_string());
        return ("Browser".to_string(), Some(target), None);
    }
    if bare_name == "codeany_computer" || bare_name.starts_with("computer_") {
        let action = str_field(input, "action")
            .unwrap_or_else(|| bare_name.strip_prefix("computer_").unwrap_or("computer"));
        let target = str_field(input, "app")
            .map(|app| format!("{action} {app}"))
            .unwrap_or_else(|| action.to_string());
        return ("Computer".to_string(), Some(target), None);
    }
    let mut path = [
        "file_path",
        "path",
        "filePath",
        "Path",
        "absolute_path",
        "AbsolutePath",
        "notebook_path",
        "target_file",
        "TargetFile",
    ]
    .iter()
    .find_map(|key| str_field(input, key))
    .or_else(|| {
        input
            .get("locations")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|loc| str_field(loc, "path"))
    })
    .map(PathBuf::from);
    let mut detail = [
        "command",
        "cmd",
        "CommandLine",
        "Command",
        "pattern",
        "Pattern",
        "query",
        "Query",
        "url",
        "Url",
        "URL",
        "description",
        "Description",
        "prompt",
        "Prompt",
        "toolSummary",
    ]
    .iter()
    .find_map(|key| match input.get(*key) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        // Codex sends commands as argv.
        Some(Value::Array(parts)) => {
            let joined = parts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            (!joined.trim().is_empty()).then_some(joined)
        }
        _ => None,
    })
    .map(|d| {
        d.strip_prefix("/bin/zsh -lc ")
            .or_else(|| d.strip_prefix("/bin/bash -lc "))
            .or_else(|| d.strip_prefix("bash -lc "))
            .or_else(|| d.strip_prefix("zsh -lc "))
            .unwrap_or(&d)
            .trim_matches(['\'', '"'])
            .to_string()
    })
    .or_else(|| path.as_ref().map(|p| p.display().to_string()));

    let has_command = ["command", "cmd", "CommandLine", "Command"]
        .iter()
        .any(|key| input.get(*key).is_some());
    let has_edit_input = [
        "Replacement",
        "Edits",
        "Content",
        "Target",
        "old_string",
        "new_string",
        "content",
        "changes",
        "Overwrite",
        "Append",
    ]
    .iter()
    .any(|key| input.get(*key).is_some());
    let acp_kind = str_field(input, "kind");

    // Antigravity and other ACP agents often put "File <path>" (or "Read/Edit/Write <path>")
    // directly into the tool title.
    if let Some(rest) = name.strip_prefix("File ").map(str::trim).filter(|s| !s.is_empty() && !s.contains('\n')) {
        if path.is_none() {
            path = Some(PathBuf::from(rest));
        }
        if detail.is_none() {
            detail = Some(rest.to_string());
        }
        let title = if has_edit_input || acp_kind == Some("edit") {
            "Edit"
        } else if path.as_deref().is_some_and(is_image_path) {
            "View image"
        } else {
            "Read"
        };
        return (title.to_string(), detail, path);
    }
    for prefix in ["Read ", "Edit ", "Write "] {
        if let Some(rest) = name.strip_prefix(prefix).map(str::trim).filter(|s| !s.is_empty() && !s.contains('\n')) {
            if path.is_none() {
                path = Some(PathBuf::from(rest));
            }
            if detail.is_none() {
                detail = Some(rest.to_string());
            }
            break;
        }
    }

    let lower = name.to_lowercase();
    let title = if lower.contains("bash")
        || lower.contains("shell")
        || lower.contains("command")
        || lower.contains("exec")
        || has_command
    {
        if detail.is_none() && !matches!(lower.as_str(), "bash" | "shell" | "command" | "exec" | "execute") {
            detail = Some(name.to_string());
        }
        "Run"
    } else if lower.contains("edit")
        || lower.contains("write")
        || lower.contains("replace")
        || lower.contains("patch")
        || lower.contains("file_change")
    {
        "Edit"
    } else if lower.contains("image_gen") || lower.contains("imagegen") {
        "Generate image"
    } else if lower.contains("imageview") || lower.contains("view_image") {
        "View image"
    } else if lower.contains("read") || lower == "view" {
        if path.as_deref().is_some_and(is_image_path) {
            "View image"
        } else {
            "Read"
        }
    } else if lower.contains("fetch") || lower.contains("web") {
        "Web"
    } else if lower.contains("grep") || lower.contains("glob") || lower.contains("search") {
        "Search"
    } else if lower.contains("todo") || lower.contains("update_steps") {
        "Update todos"
    } else if acp_kind == Some("execute") {
        if detail.is_none() && lower != "execute" {
            detail = Some(name.to_string());
        }
        "Run"
    } else if matches!(acp_kind, Some("edit" | "delete" | "move")) || (has_edit_input && path.is_some()) {
        "Edit"
    } else if acp_kind == Some("read") {
        if path.as_deref().is_some_and(is_image_path) {
            "View image"
        } else {
            "Read"
        }
    } else if acp_kind == Some("search") {
        "Search"
    } else if acp_kind == Some("fetch") {
        "Web"
    } else if detail.is_none() && looks_like_shell_command(name) {
        detail = Some(name.to_string());
        "Run"
    } else {
        name
    };
    (title.to_string(), detail, path)
}

/// Sidebar order within each group: projects with visible threads, then empty ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectSort {
    /// Newest added first, unless manually reordered.
    #[default]
    Added,
    Name,
    /// The one with the most recent thread first; it moves as threads run.
    Recent,
}

fn default_true() -> bool {
    true
}

/// How the Agent sidebar arranges its navigation tabs and content.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarLayout {
    /// Tabbar in a pill at the bottom of the sidebar (default).
    #[default]
    Bottom,
    /// Vertical icon rail on the left edge of the sidebar.
    Left,
    /// No tabbar: show all enabled sections together in a single list.
    List,
}

/// Which sections appear in the Agent sidebar's tabbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidebarTabs {
    #[serde(default = "default_true")]
    pub projects: bool,
    #[serde(default = "default_true")]
    pub bots: bool,
    #[serde(default = "default_true")]
    pub terminal: bool,
}

impl Default for SidebarTabs {
    fn default() -> Self {
        Self {
            projects: true,
            bots: true,
            terminal: true,
        }
    }
}

impl SidebarTabs {
    pub fn normalized(mut self) -> Self {
        if !self.projects && !self.bots && !self.terminal {
            self.projects = true;
        }
        self
    }

    pub fn enabled_count(self) -> usize {
        usize::from(self.projects)
            + usize::from(self.bots)
            + usize::from(self.terminal)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default = "default_access")]
    pub access: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// Starred models, as (agent, model id).
    #[serde(default)]
    pub favorites: Vec<(String, String)>,
    /// Projects opened, most recent first.
    #[serde(default)]
    pub projects: Vec<PathBuf>,
    /// The project open when CodeAny last ran; reopened on a plain launch.
    #[serde(default)]
    pub last_project: Option<PathBuf>,
    /// The sidebar tab last shown: "code" or "chat".
    #[serde(default)]
    pub tab: Option<String>,
    /// The color theme: "system" or a built-in theme id.
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub typography: Typography,
    #[serde(default)]
    pub threads: Vec<Thread>,
    /// The nex device new threads run on; `None` is this machine.
    #[serde(default)]
    pub machine: Option<String>,
    /// The agents offered when starting or switching a thread; the others
    /// stay installed but out of the way. Codex and Claude Code at first.
    #[serde(default = "default_enabled_agents")]
    pub enabled_agents: Vec<String>,
    /// Per-device enabled agents for other machines, by device id. A device
    /// without an entry here falls back to `enabled_agents`.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub remote_enabled_agents: HashMap<String, Vec<String>>,
    /// Arguments appended to each agent's launch arguments on this machine,
    /// by agent id (Settings → Agents).
    #[serde(default)]
    pub agent_args: HashMap<String, Vec<String>>,
    /// Which sidebar tabs (Projects, Bots, Terminal) are shown.
    #[serde(default)]
    pub sidebar_tabs: SidebarTabs,
    /// Where the sidebar tabbar is placed, or whether sections stack in one list.
    #[serde(default)]
    pub sidebar_layout: SidebarLayout,
    /// Whether the Usage button is shown in the sidebar toolbar.
    #[serde(default = "default_true")]
    pub sidebar_usage: bool,
    /// The interface language's tag, or `None` to follow the system.
    #[serde(default)]
    pub language: Option<String>,
    /// Auto-archive inactive threads after this many days (`None` disables).
    #[serde(default = "default_auto_archive_days")]
    pub auto_archive_days: Option<u16>,
    /// When to compact idle Claude threads over 200k tokens.
    #[serde(default)]
    pub idle_compaction: IdleCompaction,
    #[serde(default)]
    pub flat_project_threads: bool,
    #[serde(default)]
    pub project_sort: ProjectSort,
    /// Each project's row of open tabs.
    #[serde(default)]
    pub tabs: Vec<crate::chat_tabs::TabSet>,
    /// The folder last picked on each other machine, by device id.
    #[serde(default)]
    pub remote_dirs: std::collections::HashMap<String, PathBuf>,
    /// Workspaces, each on one device, as Termany has them.
    #[serde(default)]
    pub workspaces: Vec<Workspace>,
    /// The workspace a new window shows: the one used last.
    #[serde(default)]
    pub active_workspace: Option<String>,
    /// The workspaces open in windows when CodeAny last quit, to open again.
    #[serde(default)]
    pub windows: Vec<String>,
    /// Each workspace's theme, by workspace id, kept on this device; one with
    /// none shows `theme`.
    #[serde(default)]
    pub workspace_themes: HashMap<String, String>,
    /// The bots made on this device.
    #[serde(default)]
    pub bots: Vec<crate::bots::Bot>,
    /// The groups of bots made on this device; each has a chat.
    #[serde(default)]
    pub groups: Vec<crate::bots::Group>,
    /// The scheduled tasks this device runs: the `scheduled_tasks` table.
    #[serde(skip)]
    pub tasks: Vec<crate::tasks::ScheduledTask>,
    /// The table's [`Db::tasks_stamp`] when `tasks` was last read from it.
    #[serde(skip)]
    tasks_stamp: (i64, i64),
    #[serde(skip)]
    pub(crate) db: Option<Db>,
}

/// A workspace: projects and conversations on one device, under a name and
/// an icon. One on another device is that device's own record, mounted
/// here: its name, icon and projects come from there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub title: String,
    /// An emoji, or `None` for the title's initial.
    #[serde(default)]
    pub icon: Option<String>,
    /// The device it lives on; `None` is this one.
    #[serde(default)]
    pub device: Option<String>,
    /// That device's name, for while it is offline.
    #[serde(default)]
    pub device_name: Option<String>,
    /// Its projects, beyond the folders its threads work in.
    #[serde(default)]
    pub projects: Vec<PathBuf>,
    /// The names given to its projects, by folder; one without a name
    /// shows its folder's.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub project_names: HashMap<PathBuf, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub project_icons: HashMap<PathBuf, ProjectIcon>,
    /// Projects removed from the list. Their folders and conversations are
    /// kept, so a folder is not listed again just for the threads that
    /// worked in it, until it is added back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed_projects: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ProjectIcon {
    Emoji(String),
    Png(String),
}

/// Every named project's name, by folder, for whatever shows a project:
/// kept current as the store loads and saves.
static PROJECT_NAMES: std::sync::RwLock<Option<HashMap<PathBuf, String>>> = std::sync::RwLock::new(None);

/// What a project is called: the name it was given, else its folder's.
pub fn project_label(project: &std::path::Path) -> String {
    if let Some(name) = PROJECT_NAMES.read().unwrap().as_ref().and_then(|names| names.get(project)) {
        return name.clone();
    }
    folder_label(project)
}

/// A folder's own name.
pub fn folder_label(folder: &std::path::Path) -> String {
    crate::paths::remote_file_name(folder).unwrap_or_else(|| folder.display().to_string())
}

impl Workspace {
    /// List `project`, first; one removed before is back.
    pub fn add_project(&mut self, project: &std::path::Path) {
        self.removed_projects.retain(|p| p != project);
        if !self.projects.iter().any(|p| p == project) {
            self.projects.insert(0, project.to_path_buf());
        }
    }

    /// Record `current_order` as this workspace's project order (excluding any
    /// removed projects), then move `project` to `target_ix`.
    pub fn move_project(
        &mut self,
        current_order: &[PathBuf],
        project: &std::path::Path,
        target_ix: usize,
    ) -> bool {
        let mut ordered: Vec<PathBuf> = Vec::with_capacity(current_order.len().max(self.projects.len()));
        for path in current_order {
            if !self.removed(path) && !ordered.contains(path) {
                ordered.push(path.clone());
            }
        }
        for path in &self.projects {
            if !self.removed(path) && !ordered.contains(path) {
                ordered.push(path.clone());
            }
        }
        let Some(from_ix) = ordered.iter().position(|p| p == project) else {
            return false;
        };
        let to_ix = target_ix.min(ordered.len().saturating_sub(1));
        if from_ix == to_ix {
            return false;
        }
        let moved = ordered.remove(from_ix);
        ordered.insert(to_ix, moved);
        self.projects = ordered;
        true
    }

    /// Take `project` off the list, with the name it was given. Its
    /// conversations stay, out of sight until it is added again.
    pub fn remove_project(&mut self, project: &std::path::Path) {
        self.projects.retain(|p| p != project);
        self.project_names.remove(project);
        self.project_icons.remove(project);
        if !self.removed_projects.iter().any(|p| p == project) {
            self.removed_projects.push(project.to_path_buf());
        }
    }

    /// Whether `project` was removed from the list.
    pub fn removed(&self, project: &std::path::Path) -> bool {
        self.removed_projects.iter().any(|p| p == project)
    }

    pub fn new(title: String, icon: Option<String>, device: Option<String>, device_name: Option<String>) -> Self {
        Self {
            id: crate::ids::new(crate::ids::WORKSPACE),
            title,
            icon,
            device,
            device_name,
            projects: Vec::new(),
            project_names: HashMap::new(),
            project_icons: HashMap::new(),
            removed_projects: Vec::new(),
        }
    }

    /// Whether `id` may be deleted: every device keeps at least one
    /// workspace. A server reached over SSH need not: its workspaces are
    /// kept here alone, and go with their conversations (it may be gone
    /// from Settings, and they are all that is left of it).
    pub fn deletable(all: &[Workspace], id: &str) -> bool {
        let Some(ws) = all.iter().find(|w| w.id == id) else { return false };
        ws.on_ssh_server() || all.iter().any(|w| w.id != ws.id && w.device == ws.device)
    }

    /// Whether it lives on a server reached over SSH (see `crate::ssh`).
    pub fn on_ssh_server(&self) -> bool {
        self.device.as_deref().is_some_and(|m| crate::ssh::is_ssh(m) && !crate::ssh::keeps_own(m))
    }
}

impl Store {
    pub fn bot(&self, id: &str) -> Option<&crate::bots::Bot> {
        self.bots.iter().find(|b| b.id == id)
    }

    pub fn group(&self, id: &str) -> Option<&crate::bots::Group> {
        self.groups.iter().find(|g| g.id == id)
    }

    /// The group `thread` is the chat of.
    pub fn group_of(&self, thread: &Thread) -> Option<&crate::bots::Group> {
        self.group(thread.group.as_ref()?.group.as_deref()?)
    }

    /// The workspace `bot` shows in: the one it names when that is one of
    /// its device's here, else its device's first.
    pub fn bot_workspace(&self, bot: &crate::bots::Bot) -> Option<&Workspace> {
        let mut on_device = self.workspaces.iter().filter(|w| w.device == bot.device);
        let first = on_device.clone().next();
        bot.workspace.as_ref().and_then(|id| on_device.find(|w| &w.id == id)).or(first)
    }

    /// The workspace the window shows.
    pub fn active_workspace(&self) -> Option<&Workspace> {
        let id = self.active_workspace.as_ref()?;
        self.workspaces.iter().find(|w| &w.id == id)
    }

    /// Freeze `created_at` on legacy persisted threads so their sidebar order
    /// stops moving on subsequent updates.
    pub fn backfill_created_at(&mut self) -> bool {
        let mut changed = false;
        for thread in &mut self.threads {
            if thread.created_at == 0 {
                let ts = thread.effective_created_at();
                if ts > 0 {
                    thread.created_at = ts;
                    changed = true;
                }
            }
        }
        changed
    }

    /// Collapse legacy per-project tab sets belonging to the same workspace
    /// into one single-tab workspace record (preserving the active tab).
    pub fn merge_workspace_tabs(&mut self) -> bool {
        let mut merged: Vec<crate::chat_tabs::TabSet> = Vec::with_capacity(self.tabs.len());
        let mut changed = false;
        for mut set in std::mem::take(&mut self.tabs) {
            if set.project.is_some() {
                set.project = None;
                changed = true;
            }
            if set.tabs.len() != 1 || set.active != 0 {
                set.normalize();
                changed = true;
            }
            if let Some(existing) = merged.iter_mut().find(|m| m.workspace == set.workspace) {
                existing.merge_from(set);
                changed = true;
            } else {
                merged.push(set);
            }
        }
        self.tabs = merged;
        changed
    }

    /// Close the tabs showing a thread of another workspace: each workspace's
    /// row of tabs holds its own threads only.
    pub fn drop_foreign_tabs(&mut self) {
        let homes: std::collections::HashMap<u64, Option<String>> =
            self.threads.iter().map(|t| (t.id, self.workspace_of(t).map(|w| w.id.clone()))).collect();
        for set in &mut self.tabs {
            let Some(workspace) = set.workspace.clone() else { continue };
            // A thread not known (yet) is left to the sweep of gone threads.
            set.retain_threads(|id| homes.get(&id).is_none_or(|home| home.as_ref() == Some(&workspace)));
        }
    }

    /// Discard tabs that this desktop cannot open, including tabs saved before workspaces.
    pub fn close_hidden_chat_tabs(&mut self) {
        let hidden: std::collections::HashSet<_> =
            self.threads.iter().filter(|thread| !thread.can_open_chat()).map(|thread| thread.id).collect();
        if !hidden.is_empty() {
            for set in &mut self.tabs {
                set.retain_threads(|id| !hidden.contains(&id));
            }
        }
    }

    /// The workspace `thread` shows in: the one it names when that is one
    /// of its device's here, else its device's first.
    pub fn workspace_of(&self, thread: &Thread) -> Option<&Workspace> {
        let mut on_device = self.workspaces.iter().filter(|w| w.device == thread.machine);
        let first = on_device.clone().next();
        thread
            .workspace
            .as_ref()
            .and_then(|id| on_device.find(|w| &w.id == id))
            .or(first)
    }

    /// Give every device that threads run on a workspace, so nothing from
    /// before workspaces goes missing; and pick one to show.
    pub fn ensure_workspaces(&mut self, this_device: &str) {
        if !self.workspaces.iter().any(|w| w.device.is_none()) {
            let mut local = Workspace::new(this_device.to_string(), Some("⭐".into()), None, None);
            local.projects = self.projects.clone();
            self.workspaces.insert(0, local);
        }
        let mut machines: Vec<(String, Option<String>)> = Vec::new();
        for thread in &self.threads {
            if let Some(machine) = &thread.machine {
                if !machines.iter().any(|(m, _)| m == machine) {
                    machines.push((machine.clone(), thread.machine_name.clone()));
                }
            }
        }
        for (machine, name) in machines {
            if !self.workspaces.iter().any(|w| w.device.as_deref() == Some(machine.as_str())) {
                let title = name.clone().unwrap_or_else(|| machine.clone());
                self.workspaces.push(Workspace::new(title, Some("💻".into()), Some(machine), name));
            }
        }
        if self.active_workspace().is_none() {
            // Where the window was: the device new threads ran on.
            let id = self
                .workspaces
                .iter()
                .find(|w| w.device == self.machine)
                .or(self.workspaces.first())
                .map(|w| w.id.clone());
            self.active_workspace = id;
        }
    }
}

fn default_enabled_agents() -> Vec<String> {
    vec!["codex".into(), "claude".into()]
}

fn default_access() -> String {
    "full".into()
}

fn default_auto_archive_days() -> Option<u16> {
    DEFAULT_AUTO_ARCHIVE_DAYS
}

impl Default for Store {
    fn default() -> Self {
        Self {
            agent: None,
            access: default_access(),
            model: None,
            effort: None,
            favorites: Vec::new(),
            projects: Vec::new(),
            last_project: None,
            tab: None,
            theme: None,
            typography: Default::default(),
            threads: Vec::new(),
            machine: None,
            tabs: Vec::new(),
            sidebar_tabs: SidebarTabs::default(),
            sidebar_layout: SidebarLayout::default(),
            sidebar_usage: true,
            language: None,
            auto_archive_days: DEFAULT_AUTO_ARCHIVE_DAYS,
            idle_compaction: IdleCompaction::default(),
            flat_project_threads: false,
            project_sort: ProjectSort::default(),
            agent_args: HashMap::new(),
            enabled_agents: default_enabled_agents(),
            remote_enabled_agents: HashMap::new(),
            remote_dirs: Default::default(),
            workspaces: Vec::new(),
            active_workspace: None,
            windows: Vec::new(),
            workspace_themes: HashMap::new(),
            bots: Vec::new(),
            groups: Vec::new(),
            tasks: Vec::new(),
            tasks_stamp: (0, 0),
            db: None,
        }
    }
}

/// The message of a provider error an agent passed off as its answer, like
/// `400 {"type":"error","error":{"message":"Your credit balance is too low…"}}`
/// or `API Error: 529 {"error":{…}}`; `None` for anything else.
pub fn provider_error(text: &str) -> Option<String> {
    let text = text.trim();
    let brace = text.find('{')?;
    let prefix = text[..brace].trim();
    // Only a short lead-in: a status code, maybe "API Error:".
    if prefix.len() > 40 {
        return None;
    }
    let status = prefix
        .split(|c: char| !c.is_ascii_digit())
        .find(|n| n.len() == 3 && matches!(n.as_bytes()[0], b'4' | b'5'));
    if status.is_none() && !prefix.is_empty() && !prefix.to_ascii_lowercase().contains("error") {
        return None;
    }
    let mut values = serde_json::Deserializer::from_str(&text[brace..]).into_iter::<Value>();
    let json = values.next()?.ok()?;
    let error = json.get("error")?;
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .or_else(|| json.get("message").and_then(Value::as_str))?;
    Some(match status {
        Some(code) => format!("{message} ({code})"),
        None => message.to_string(),
    })
}

/// Remove what CodeAny keeps for a thread on disk: the images its tools
/// saved and the user pasted, and its working folder if it had no project.
pub fn delete_thread_files(thread: &Thread) {
    if thread.is_group_chat() {
        // The group's profile and workspace; a folder chosen for it stays.
        if thread.machine.is_none()
            && let Some(group) = thread.group.as_ref().and_then(|c| c.group.as_deref())
        {
            let _ = std::fs::remove_dir_all(crate::paths::group_dir(group));
        }
    } else if thread.project.is_none() && thread.machine.is_none() && !thread.is_bot_space() {
        // A bot's thread leaves its chat's workspace to the chat.
        let _ = std::fs::remove_dir_all(thread.own_dir());
    }
    for item in &thread.items {
        let images = match item {
            ChatItem::Tool { images, .. } => images,
            ChatItem::User(message) => &message.images,
            _ => continue,
        };
        for path in images {
            // Only files CodeAny saved; never an image the user pointed at.
            if path.starts_with(crate::paths::images()) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Whether a file looks like an image an agent can open.
pub fn is_image_path(path: &std::path::Path) -> bool {
    crate::paths::remote_extension(path).is_some_and(|ext| {
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp"
        )
    })
}

impl Store {
    /// Open `~/.codeany/codeany.db`.
    pub fn load() -> Self {
        let path = crate::paths::database();
        let mut store = match Db::open(&path) {
            Ok(db) => Store {
                agent: db.setting("agent").flatten(),
                access: db.setting("access").unwrap_or_else(default_access),
                model: db.setting("model").flatten(),
                effort: db.setting("effort").flatten(),
                favorites: db.setting("favorites").unwrap_or_default(),
                projects: db.setting("projects").unwrap_or_default(),
                last_project: db.setting("last_project").flatten(),
                tab: db.setting("sidebar_tab").flatten(),
                sidebar_tabs: db.setting::<SidebarTabs>("sidebar_tabs").unwrap_or_default().normalized(),
                sidebar_layout: db.setting("sidebar_layout").unwrap_or_default(),
                sidebar_usage: db.setting("sidebar_usage").unwrap_or(true),
                theme: db.setting("theme").flatten(),
                typography: db.setting("typography").unwrap_or_default(),
                threads: db.load_threads(),
                machine: db.setting("machine").flatten(),
                tabs: db.setting("tabs").unwrap_or_default(),
                language: db.setting("language").flatten(),
                auto_archive_days: db.setting::<Option<u16>>("auto_archive_days").unwrap_or(DEFAULT_AUTO_ARCHIVE_DAYS),
                idle_compaction: db.setting("idle_compaction").unwrap_or_default(),
                flat_project_threads: db.setting("flat_project_threads").unwrap_or_default(),
                project_sort: db.setting("project_sort").unwrap_or_default(),
                agent_args: db.setting("agent_args").unwrap_or_default(),
                enabled_agents: db.setting("enabled_agents").unwrap_or_else(default_enabled_agents),
                remote_enabled_agents: db.setting("remote_enabled_agents").unwrap_or_default(),
                remote_dirs: db.setting("remote_dirs").unwrap_or_default(),
                workspaces: db.setting("workspaces").unwrap_or_default(),
                active_workspace: db.setting("active_workspace").flatten(),
                windows: db.setting("windows").unwrap_or_default(),
                workspace_themes: db.setting("workspace_themes").unwrap_or_default(),
                bots: db.setting("bots").unwrap_or_default(),
                groups: db.setting("groups").unwrap_or_default(),
                tasks: db.load_tasks(),
                tasks_stamp: db.tasks_stamp(),
                db: Some(db),
            },
            Err(err) => {
                eprintln!("codeany: cannot open the database: {err}");
                Store::default()
            }
        };
        store.drop_other_devices();
        store.migrate_isolated_agent_sessions();
        // Threads are written off the UI thread from now on.
        if let Some(db) = &store.db {
            crate::db::start_writer(db, &path);
        }
        store.publish_project_names();
        store
    }

    /// What another device keeps is shown only while it is connected,
    /// never from here: copies a former version kept are dropped (the next
    /// save deletes their rows).
    fn drop_other_devices(&mut self) {
        self.threads.retain(|t| kept_here(t.machine.as_deref()));
        self.workspaces.retain(|w| kept_here(w.device.as_deref()));
        self.tasks.retain(|t| t.device.is_none());
        self.bots.retain(|b| b.device.is_none());
        self.groups.retain(|g| g.device.is_none());
    }

    /// One-time migration when local agents move to isolated data homes under
    /// `~/.codeany/agent/agents/<agent>`: clears pre-isolation `native_ids` and
    /// `seen` cursors for isolated local agents so existing threads seamlessly
    /// continue via `handoff_context` in the isolated home instead of failing
    /// to resume an old native conversation from the user's own home.
    fn migrate_isolated_agent_sessions(&mut self) {
        let Some(db) = self.db.as_ref() else { return };
        if db.setting::<u32>("agent_isolation_version").unwrap_or(0) >= 1 {
            return;
        }
        let changed = clear_legacy_isolated_native_ids(&mut self.threads, crate::agl_bridge::is_agent_isolated);
        if changed && let Err(err) = db.save_threads(&self.threads) {
            eprintln!("codeany: could not save migrated threads for agent isolation: {err}");
            return;
        }
        db.set_setting("agent_isolation_version", &1u32);
    }
}

fn clear_legacy_isolated_native_ids(
    threads: &mut [Thread],
    is_isolated: impl Fn(&str) -> bool,
) -> bool {
    let mut changed = false;
    for thread in threads.iter_mut() {
        if thread.machine.is_some() {
            continue;
        }
        let to_clear: Vec<String> = thread
            .native_ids
            .keys()
            .filter(|agent| is_isolated(agent))
            .cloned()
            .collect();
        for agent in to_clear {
            thread.native_ids.remove(&agent);
            thread.seen.remove(&agent);
            changed = true;
        }
    }
    changed
}

impl Store {

    /// Drop ordinary threads that have no transcript items (e.g. left over
    /// after a first turn failed before starting and the service restarted).
    pub(crate) fn drop_empty_threads(&mut self) -> bool {
        let before = self.threads.len();
        self.threads.retain(|t| t.is_bot_space() || !t.items.is_empty());
        self.threads.len() != before
    }

    /// Tell [`project_label`] what the projects are called. This device's
    /// names win where a folder of the same path is named elsewhere too.
    pub fn publish_project_names(&self) {
        *PROJECT_NAMES.write().unwrap() = Some(self.project_names());
    }

    fn project_names(&self) -> HashMap<PathBuf, String> {
        let mut names = HashMap::new();
        for remote in [true, false] {
            for ws in self.workspaces.iter().filter(|w| w.device.is_some() == remote) {
                names.extend(ws.project_names.iter().map(|(folder, name)| (folder.clone(), name.clone())));
            }
        }
        names
    }

    /// Open a run of task `id` (see [`Db::begin_task_run`]): its record,
    /// when one could be kept. `Err` when another CodeAny on this database
    /// already took the run that was due at `due_at`.
    pub fn begin_task_run(&self, id: &str, due_at: Option<i64>) -> Result<Option<i64>, ()> {
        let Some(db) = &self.db else { return Ok(None) };
        match db.begin_task_run(id, due_at, now_secs() as i64) {
            Ok(None) if due_at.is_some() => Err(()),
            Ok(run) => Ok(run),
            // Running without a record beats not running: the claim only guards a rare overlap.
            Err(err) => {
                eprintln!("codeany: recording a scheduled run failed: {err}");
                Ok(None)
            }
        }
    }

    pub fn finish_task_run(&self, run: i64, status: crate::tasks::RunStatus, error: Option<&str>, thread: Option<u64>) {
        if let Some(db) = &self.db {
            db.finish_task_run(run, status, error, thread, now_secs() as i64);
        }
    }

    pub fn record_missed_run(&self, id: &str, due_at: i64, error: &str) {
        if let Some(db) = &self.db {
            db.record_missed_run(id, due_at, error, now_secs() as i64);
        }
    }

    pub fn fail_open_task_runs(&self, id: &str, error: &str) {
        if let Some(db) = &self.db {
            db.fail_open_task_runs(id, error, now_secs() as i64);
        }
    }

    /// Take the scheduled tasks as another CodeAny on this database last
    /// wrote them, when any row changed; whether they differ from these.
    pub fn reload_tasks(&mut self) -> bool {
        let Some(db) = &self.db else { return false };
        let stamp = db.tasks_stamp();
        if stamp == self.tasks_stamp {
            return false;
        }
        let mut tasks = db.load_tasks();
        let remote: Vec<_> = self.tasks.iter().filter(|t| t.device.is_some()).cloned().collect();
        tasks.extend(remote);
        let changed = tasks != self.tasks;
        self.tasks = tasks;
        self.tasks_stamp = stamp;
        changed
    }

    /// Write what changed.
    pub fn save(&self) {
        self.publish_project_names();
        if crate::desktop_core::is_client() {
            if let Err(err) = crate::desktop_core::client::save(self) {
                eprintln!("codeany: saving desktop changes: {err:#}");
            }
            return;
        }
        let Some(db) = &self.db else { return };
        db.set_setting("agent", &self.agent);
        db.set_setting("access", &self.access);
        db.set_setting("model", &self.model);
        db.set_setting("effort", &self.effort);
        db.set_setting("favorites", &self.favorites);
        db.set_setting("projects", &self.projects);
        db.set_setting("last_project", &self.last_project);
        db.set_setting("sidebar_tab", &self.tab);
        db.set_setting("sidebar_tabs", &self.sidebar_tabs);
        db.set_setting("sidebar_layout", &self.sidebar_layout);
        db.set_setting("sidebar_usage", &self.sidebar_usage);
        db.set_setting("theme", &self.theme);
        db.set_setting("typography", &self.typography);
        db.set_setting("machine", &self.machine);
        db.set_setting("tabs", &self.tabs);
        db.set_setting("language", &self.language);
        db.set_setting("auto_archive_days", &self.auto_archive_days);
        db.set_setting("idle_compaction", &self.idle_compaction);
        db.set_setting("flat_project_threads", &self.flat_project_threads);
        db.set_setting("project_sort", &self.project_sort);
        db.set_setting("agent_args", &self.agent_args);
        db.set_setting("enabled_agents", &self.enabled_agents);
        db.set_setting("remote_enabled_agents", &self.remote_enabled_agents);
        db.set_setting("remote_dirs", &self.remote_dirs);
        let workspaces: Vec<&Workspace> = self.workspaces.iter().filter(|w| kept_here(w.device.as_deref())).collect();
        db.set_setting("workspaces", &workspaces);
        db.set_setting("active_workspace", &self.active_workspace);
        db.set_setting("windows", &self.windows);
        db.set_setting("workspace_themes", &self.workspace_themes);
        let bots: Vec<&crate::bots::Bot> = self.bots.iter().filter(|b| b.device.is_none()).collect();
        db.set_setting("bots", &bots);
        let groups: Vec<&crate::bots::Group> = self.groups.iter().filter(|g| g.device.is_none()).collect();
        db.set_setting("groups", &groups);
        let local_tasks: Vec<crate::tasks::ScheduledTask> =
            self.tasks.iter().filter(|t| t.device.is_none()).cloned().collect();
        if let Err(err) = db.save_tasks(&local_tasks) {
            eprintln!("codeany: saving scheduled tasks failed: {err}");
        }
        // A copy is cheap next to serializing every item to see what changed;
        // that happens on the writer's thread. Ordinary threads with no items
        // stay in memory only while their first prompt is in flight so a failed
        // launch never leaves an empty ghost thread across restarts.
        let threads: Vec<Thread> = self
            .threads
            .iter()
            .filter(|t| kept_here(t.machine.as_deref()) && (t.is_bot_space() || !t.items.is_empty()))
            .cloned()
            .collect();
        if !crate::db::save_in_background(threads.clone()) {
            if let Err(err) = db.save_threads(&threads) {
                eprintln!("codeany: saving threads failed: {err}");
            }
        }
        // Serve the threads that run here; write others back to their device.
        crate::sync::saved(&self.threads);
        crate::sync::saved_workspaces(&self.workspaces);
        crate::sync::saved_bots(&self.bots, &self.groups);
    }

    /// Enabled agent ids for `machine` (`None` is this device). Remote devices
    /// that haven't been customized yet inherit this device's `enabled_agents`.
    pub fn enabled_agents_for(&self, machine: Option<&str>) -> &[String] {
        match machine {
            Some(id) => self
                .remote_enabled_agents
                .get(id)
                .map(Vec::as_slice)
                .unwrap_or(&self.enabled_agents),
            None => &self.enabled_agents,
        }
    }

    pub fn is_agent_enabled_for(&self, machine: Option<&str>, agent: &str) -> bool {
        self.enabled_agents_for(machine).iter().any(|a| a == agent)
    }

    pub fn set_agent_enabled_for(&mut self, machine: Option<&str>, agent: &str, enabled: bool) {
        let list = match machine {
            Some(id) => self
                .remote_enabled_agents
                .entry(id.to_owned())
                .or_insert_with(|| self.enabled_agents.clone()),
            None => &mut self.enabled_agents,
        };
        list.retain(|a| a != agent);
        if enabled {
            list.push(agent.to_owned());
        }
    }
}

/// Id prefix of the one workspace an older CodeAny (without workspaces)
/// offers: all of that device's conversations.
pub const LEGACY_WORKSPACE: &str = "legacy:";

/// A preset maximum width for chat content or the message composer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WidthPreset {
    #[default]
    Default,
    Medium,
    Wide,
    Full,
}

impl WidthPreset {
    pub const ALL: [Self; 4] = [Self::Default, Self::Medium, Self::Wide, Self::Full];

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default (720 px)",
            Self::Medium => "Medium (960 px)",
            Self::Wide => "Wide (1200 px)",
            Self::Full => "Full",
        }
    }

    pub fn max_px(self) -> Option<f32> {
        match self {
            Self::Default => Some(720.),
            Self::Medium => Some(960.),
            Self::Wide => Some(1200.),
            Self::Full => None,
        }
    }
}

/// The interface's font and layout widths, as chosen in Settings.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Typography {
    pub family: Option<String>,
    pub size: u8,
    pub content_width: WidthPreset,
    pub composer_width: WidthPreset,
}

impl Default for Typography {
    fn default() -> Self {
        Self {
            family: None,
            size: 14,
            content_width: WidthPreset::Default,
            composer_width: WidthPreset::Default,
        }
    }
}

impl Typography {
    pub const SIZES: std::ops::RangeInclusive<u8> = 11..=20;
}

/// Whether what runs on `machine` is kept in this device's database: its
/// own, and legacy SSH records until their migration commits. What
/// another CodeAny device owns lives there alone and shows here only while
/// that device is connected.
pub fn kept_here(machine: Option<&str>) -> bool {
    machine.is_none_or(|m| crate::ssh::is_ssh(m) && !crate::ssh::keeps_own(m))
}

/// A cheap measure of how much an item shows, which changes whenever it
/// grows or changes state: to notice changes without comparing contents.
pub fn item_weight(item: &ChatItem) -> usize {
    let text = |t: &Option<String>| t.as_ref().map_or(0, String::len);
    match item {
        ChatItem::User(message) => message.text.len() + message.images.len(),
        ChatItem::Assistant(t) | ChatItem::Thinking(t) | ChatItem::Error(t) => t.len(),
        ChatItem::Tool { title, detail, output, status, code, images, .. } => {
            title.len() + text(detail) + text(output) + text(code) + images.len() + (*status as usize) * 1_000_003
        }
        ChatItem::Approval { title, detail, options, decision, .. } => {
            title.len() + text(detail) + options.len() + text(decision) * 7 + usize::from(decision.is_some())
        }
        ChatItem::Question { questions, answers, resolved_by, .. } => {
            questions.len() * 13
                + answers.as_ref().map_or(0, HashMap::len) * 7
                + text(resolved_by)
                + usize::from(resolved_by.is_some())
        }
        ChatItem::Plan(entries) => entries.len() + format!("{entries:?}").len(),
        ChatItem::TurnEnd { ms, at, .. } => ms.unwrap_or(0) as usize ^ at.unwrap_or(0) as usize,
        ChatItem::Handoff { from_label, to_label, .. } => from_label.len() + to_label.len(),
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}



/// "4:38 PM" today, "Oct 12, 4:38 PM" before that, in local time.
pub fn clock_time(secs: u64) -> String {
    use chrono::{Datelike as _, Local, TimeZone as _, Timelike as _};
    let local = |secs: u64| Local.timestamp_opt(secs as i64, 0).single();
    let (Some(tm), Some(today)) = (local(secs), local(now_secs())) else {
        return String::new();
    };
    let hour = match tm.hour() % 12 {
        0 => 12,
        h => h,
    };
    let time = format!("{hour}:{:02}", tm.minute());
    let clock = tf(if tm.hour() < 12 { "{time} AM" } else { "{time} PM" }, &[("time", time)]);
    if tm.date_naive() == today.date_naive() {
        return clock;
    }
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    tf(
        "{month} {day}, {clock}",
        &[
            ("month", t(MONTHS[tm.month0() as usize]).to_string()),
            ("day", tm.day().to_string()),
            ("clock", clock),
        ],
    )
}

pub fn relative_time(secs: u64) -> String {
    let elapsed = now_secs().saturating_sub(secs);
    match elapsed {
        0..60 => t("now").into(),
        60..3600 => tf("{n}m", &[("n", (elapsed / 60).to_string())]),
        3600..86400 => tf("{n}h", &[("n", (elapsed / 3600).to_string())]),
        _ => tf("{n}d", &[("n", (elapsed / 86400).to_string())]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_reads_back_as_the_message_sent() {
        let plain = UserMessage::from("hi");
        assert_eq!(UserMessage::from_prompt(&plain.prompt()), plain);

        let attached = UserMessage { text: "look\n\nat this".into(), images: vec!["/tmp/a.png".into(), "/tmp/b.png".into()], ..Default::default() };
        assert_eq!(UserMessage::from_prompt(&attached.prompt()), attached);

        let only = UserMessage { text: String::new(), images: vec!["/tmp/report.pdf".into()], ..Default::default() };
        assert_eq!(UserMessage::from_prompt(&only.prompt()), only);

        let prefixed = format!(
            "<codeany-devices>\nyou may reach mbp\n</codeany-devices>\n\nContext handoff: …\n<transcript>\nUser: x\n</transcript>\n\n{}",
            attached.prompt()
        );
        assert_eq!(UserMessage::from_prompt(&prefixed), attached);
    }

    #[test]
    fn plan_updates_in_place_within_a_turn() {
        let mut thread = Thread::new(None, "claude".into(), "full".into());
        thread.items.push(ChatItem::User("go".into()));
        for status in ["pending", "completed"] {
            thread.apply(AgentEvent::Plan {
                entries: serde_json::json!([{"content": "step", "status": status}]),
            });
        }
        let plans: Vec<_> = thread.items.iter().filter(|i| matches!(i, ChatItem::Plan(_))).collect();
        assert_eq!(plans.len(), 1);
        assert!(matches!(plans[0], ChatItem::Plan(e) if e[0].status == "completed"));
    }
}

#[cfg(test)]
mod cua_tests {
    use super::*;

    #[test]
    fn cua_calls_use_their_title_and_keep_their_code() {
        let mut thread = Thread::new(None, "codex".into(), "full".into());
        thread.apply(AgentEvent::ToolStart {
            call_id: "c1".into(),
            name: "cua_repl.js".into(),
            input: serde_json::json!({"code": "await cua.createBrowserTab(\"1\", url)", "title": "Open example.com"}),
        });
        let ChatItem::Tool { title, detail, code, .. } = &thread.items[0] else { panic!() };
        assert_eq!(title, "Browser");
        assert_eq!(detail.as_deref(), Some("Open example.com"));
        assert!(code.as_deref().unwrap().contains("createBrowserTab"));
    }

    #[test]
    fn acp_and_antigravity_tool_calls_normalize_cleanly() {
        // Antigravity read_file with PascalCase `Path` and "File <path>" title.
        let (title, detail, path) = describe_tool(
            "File src/agent_panel.rs",
            &serde_json::json!({"Path": "/repo/src/agent_panel.rs", "StartLine": 1}),
        );
        assert_eq!(title, "Read");
        assert_eq!(detail.as_deref(), Some("/repo/src/agent_panel.rs"));
        assert_eq!(path.as_deref(), Some(std::path::Path::new("/repo/src/agent_panel.rs")));

        // Image read becomes View image.
        let (title, detail, _) = describe_tool(
            "File ../../.codeany/images/paste-1.png",
            &serde_json::json!({}),
        );
        assert_eq!(title, "View image");
        assert_eq!(detail.as_deref(), Some("../../.codeany/images/paste-1.png"));

        // Edit with "File <path>" title and Replacement/Target keys becomes Edit.
        let (title, detail, _) = describe_tool(
            "File src/themes.rs",
            &serde_json::json!({"Path": "src/themes.rs", "Target": "a", "Replacement": "b"}),
        );
        assert_eq!(title, "Edit");
        assert_eq!(detail.as_deref(), Some("src/themes.rs"));

        // Bare "Read" with ACP `locations` fallback still gets its path.
        let (title, detail, path) = describe_tool(
            "read",
            &serde_json::json!({"kind": "read", "locations": [{"path": "src/style.rs"}]}),
        );
        assert_eq!(title, "Read");
        assert_eq!(detail.as_deref(), Some("src/style.rs"));
        assert_eq!(path.as_deref(), Some(std::path::Path::new("src/style.rs")));

        // Antigravity run_command with CommandLine and raw command title.
        let (title, detail, _) = describe_tool(
            "rg -n \"secondary\" src/style.rs",
            &serde_json::json!({"CommandLine": "rg -n \"secondary\" src/style.rs"}),
        );
        assert_eq!(title, "Run");
        assert_eq!(detail.as_deref(), Some("rg -n \"secondary\" src/style.rs"));

        // Raw shell command title even when rawInput is empty.
        let (title, detail, _) = describe_tool(
            "rg -n -B 35 \"render_bot_composer_box\" src/agent_panel.rs",
            &serde_json::json!({}),
        );
        assert_eq!(title, "Run");
        assert_eq!(
            detail.as_deref(),
            Some("rg -n -B 35 \"render_bot_composer_box\" src/agent_panel.rs"),
        );

        // Generic ACP tool title "Run manage_task" is not misclassified as shell Run.
        let (title, _, _) = describe_tool("Run manage_task", &serde_json::json!({"Action": "list"}));
        assert_eq!(title, "Run manage_task");

        // search_web maps to Web rather than Search.
        let (title, detail, _) = describe_tool("search_web", &serde_json::json!({"query": "gpui list"}));
        assert_eq!(title, "Web");
        assert_eq!(detail.as_deref(), Some("gpui list"));

        // update_steps maps to Update todos.
        let (title, _, _) = describe_tool("update_steps", &serde_json::json!({"steps": []}));
        assert_eq!(title, "Update todos");
    }

    #[test]
    fn remote_enabled_agents_inherit_until_customized_per_device() {
        let mut store = Store::default();
        assert!(store.is_agent_enabled_for(None, "codex"));
        assert!(store.is_agent_enabled_for(Some("mini"), "codex"));
        assert!(!store.is_agent_enabled_for(Some("mini"), "antigravity"));

        // Enabling on mini does not affect local or other untouched devices.
        store.set_agent_enabled_for(Some("mini"), "antigravity", true);
        assert!(store.is_agent_enabled_for(Some("mini"), "antigravity"));
        assert!(store.is_agent_enabled_for(Some("mini"), "codex"));
        assert!(!store.is_agent_enabled_for(None, "antigravity"));
        assert!(!store.is_agent_enabled_for(Some("alius"), "antigravity"));

        // Disabling on mini keeps codex enabled locally.
        store.set_agent_enabled_for(Some("mini"), "codex", false);
        assert!(!store.is_agent_enabled_for(Some("mini"), "codex"));
        assert!(store.is_agent_enabled_for(None, "codex"));

        // Changing local still propagates to untouched devices (alius), not mini.
        store.set_agent_enabled_for(None, "gemini", true);
        assert!(store.is_agent_enabled_for(Some("alius"), "gemini"));
        assert!(!store.is_agent_enabled_for(Some("mini"), "gemini"));
    }
}

#[cfg(test)]
mod handoff_tests {
    use super::*;

    fn turn(thread: &mut Thread, user: &str, reply: &str) {
        thread.items.push(ChatItem::User(user.into()));
        thread.apply(AgentEvent::TextDelta { text: reply.into(), phase: None });
        thread.apply(AgentEvent::TurnEnded {
            turn_id: "t".into(),
            outcome: "completed".into(),
            error: None,
            error_code: None,
            usage: None,
            timing: None,
            text: None,
        });
    }

    #[test]
    fn each_agent_gets_only_what_it_missed() {
        let mut thread = Thread::new(None, "codex".into(), "full".into());
        assert!(thread.handoff_context().is_none());
        turn(&mut thread, "hi", "hello from codex");

        thread.switch("claude".into(), None, "GPT".into(), "Claude".into());
        let context = thread.handoff_context().unwrap();
        assert!(context.contains("User: hi") && context.contains("hello from codex"));
        turn(&mut thread, "and you?", "hello from claude");
        assert!(thread.handoff_context().is_none());

        thread.switch("codex".into(), None, "Claude".into(), "GPT".into());
        let context = thread.handoff_context().unwrap();
        assert!(!context.contains("User: hi"), "codex already saw the first turn");
        assert!(context.contains("hello from claude"));
    }

    #[test]
    fn a_fresh_prompt_starts_new_named_sessions_for_every_agent() {
        let mut thread = Thread::new(None, "codex".into(), "full".into());
        let original = thread.session_name(None);
        turn(&mut thread, "obsolete request", "obsolete answer");
        let fresh = thread.session_name(Some("scheduled-1"));
        assert_ne!(fresh, original);
        thread.session_epoch = Some("scheduled-1".into());
        thread.items.push(ChatItem::User(UserMessage { text: "new task".into(), fresh: true, ..Default::default() }));
        let mut restored: Thread = serde_json::from_value(serde_json::to_value(&thread).unwrap()).unwrap();
        assert_eq!(restored.session_name(None), fresh);
        restored.switch("new agent".into(), None, "Codex".into(), "New".into());
        let context = restored.handoff_context().unwrap();
        assert!(context.contains("new task") && !context.contains("obsolete"));
        restored.switch("codex".into(), None, "New".into(), "Codex".into());
        assert_eq!(restored.session_name(None), fresh);
    }

}


#[cfg(test)]
mod worktree_plan_tests {
    use super::*;

    #[test]
    fn uses_the_remote_windows_repository_name_with_either_separator() {
        for repo in [r"C:\dev\project", "C:/dev/project"] {
            let git = crate::git::ProjectGit {
                repo: repo.into(),
                worktrees: r"C:\cache\worktrees\project".into(),
                shared_worktrees: Some(r"C:\cache\worktrees".into()),
                path_separator: '\\',
                branch: None,
                branches: Vec::new(),
            };
            let worktree = Worktree::from_project(&git, 23, "fix");
            assert_eq!(worktree.path.to_string_lossy(), format!(r"C:\cache\worktrees\{}\project", worktree.id));
        }
    }

    #[test]
    fn names_the_branch_after_the_title() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let plan = Worktree::plan(&src, 1_700_000_123_456, "Fix the Login bug!").unwrap();
        assert!(plan.id.starts_with("wt_"));
        assert_eq!(plan.branch, format!("codeany/fix-the-login-bug-{}", &plan.id[plan.id.len() - 6..]));
        assert!(plan.validate_on_host(&src).is_ok());
        // In the worktrees folder by its id, then its repository's folder.
        assert_eq!(plan.path, crate::paths::worktree_checkout(&plan.id, &plan.repo));
        // A request naming another branch, folder or id is refused.
        let mut forged = plan.clone();
        forged.branch = "main".into();
        assert!(forged.validate_on_host(&src).is_err());
        let mut forged = plan.clone();
        forged.path = std::env::temp_dir();
        assert!(forged.validate_on_host(&src).is_err());
        let mut forged = plan.clone();
        forged.id = "wt_../../etc".into();
        assert!(forged.validate_on_host(&src).is_err());
        // One made before worktrees had ids, named by its thread, still is
        // CodeAny's, with an id given later or not.
        let mut old = plan.clone();
        old.path = crate::paths::worktree_dir(&old.repo, 1_700_000_123_456);
        old.branch = "codeany/fix-the-login-bug-123456".into();
        assert!(old.validate_on_host(&src).is_ok());
        old.id = String::new();
        assert!(old.validate_on_host(&src).is_ok());
        old.branch = "codeany/fix-the-login-bug-654321".into();
        assert!(old.validate_on_host(&src).is_err());
        // A project below the repository's top maps to the same folder in the worktree.
        let rel = src.strip_prefix(&plan.repo).unwrap();
        assert_eq!(plan.dir_for(&src), plan.path.join(rel));
        let plan = Worktree::plan(&src, 42, "修一下登录").unwrap();
        assert_eq!(plan.branch, format!("codeany/worktree-{}", &plan.id[plan.id.len() - 6..]));
        // A device from before worktrees had ids gets one by the thread's id.
        let mut git = crate::git::ProjectGit::read(&src).unwrap();
        assert_eq!(git.worktrees, crate::paths::worktree_dir(&git.repo, 0).parent().unwrap());
        git.shared_worktrees = None;
        let old = Worktree::from_project(&git, 1_700_000_123_456, "Fix it");
        assert_eq!(old.branch, "codeany/fix-it-123456");
        assert_eq!(old.path, crate::paths::worktree_dir(&old.repo, 1_700_000_123_456));
        assert!(old.validate_on_host(&src).is_ok());
    }
}

#[cfg(test)]
mod provider_error_tests {
    use super::provider_error;

    #[test]
    fn spots_provider_errors_passed_off_as_answers() {
        let omp = r#"400 {"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."},"request_id":"req_1"} raw-http-request=/Users/x/.omp/logs/a.json"#;
        assert_eq!(
            provider_error(omp).as_deref(),
            Some("Your credit balance is too low to access the Anthropic API. (400)")
        );
        let claude = r#"API Error: 529 {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        assert_eq!(provider_error(claude).as_deref(), Some("Overloaded (529)"));
        // Answers that merely contain JSON are left alone.
        assert_eq!(provider_error(r#"Here is the config: {"error": {"message": "x"}}"#), None);
        assert_eq!(provider_error(r#"{"name": "codeany"}"#), None);
        assert_eq!(provider_error("All done."), None);
    }
}

#[cfg(test)]
mod project_tests {
    use super::*;

    #[test]
    fn a_removed_project_stays_off_the_list_until_it_is_added_again() {
        let folder = PathBuf::from("/Users/me/code/api-server");
        let mut ws = Workspace::new("mbp".into(), None, None, None);
        ws.add_project(&folder);
        ws.project_names.insert(folder.clone(), "Billing API".into());
        ws.remove_project(&folder);
        assert!(ws.removed(&folder) && ws.projects.is_empty() && ws.project_names.is_empty());
        ws.add_project(&folder);
        ws.add_project(&folder);
        assert!(!ws.removed(&folder));
        assert_eq!(ws.projects, vec![folder]);
    }

    #[test]
    fn this_devices_name_for_a_folder_wins() {
        let folder = PathBuf::from("/Users/me/code/api-server");
        let mut store = Store::default();
        let mut here = Workspace::new("mbp".into(), None, None, None);
        here.project_names.insert(folder.clone(), "Billing API".into());
        let mut there = Workspace::new("mini".into(), None, Some("dev1".into()), None);
        there.project_names.insert(folder.clone(), "Mini's API".into());
        there.project_names.insert(PathBuf::from("/srv/site"), "Site".into());
        store.workspaces = vec![here, there];
        let names = store.project_names();
        assert_eq!(names[&folder], "Billing API");
        assert_eq!(names[std::path::Path::new("/srv/site")], "Site");
        assert_eq!(folder_label(&folder), "api-server");
    }

    #[test]
    fn move_project_reorders_and_materializes_implicit_projects() {
        let a = PathBuf::from("/code/alpha");
        let b = PathBuf::from("/code/beta");
        let c = PathBuf::from("/code/gamma");
        let removed = PathBuf::from("/code/removed");

        let mut ws = Workspace::new("mbp".into(), None, None, None);
        ws.projects = vec![a.clone(), b.clone()];
        ws.removed_projects = vec![removed.clone()];

        // Implicit project `c` (from threads) is included in current_order and
        // becomes persisted when reordered; removed projects are ignored.
        let current = vec![a.clone(), b.clone(), c.clone(), removed.clone()];
        assert!(ws.move_project(&current, &c, 0));
        assert_eq!(ws.projects, vec![c.clone(), a.clone(), b.clone()]);

        // Moving to the same index is a no-op.
        assert!(!ws.move_project(&ws.projects.clone(), &a, 1));

        // Moving past the end clamps to the last index.
        assert!(ws.move_project(&ws.projects.clone(), &c, 99));
        assert_eq!(ws.projects, vec![a, b, c]);
    }
}

#[cfg(test)]
mod workspace_tests {
    #[test]
    fn every_device_keeps_a_workspace() {
        let mut a = super::Workspace::new("a".into(), None, None, None);
        a.id = "a".into();
        let mut b = super::Workspace::new("b".into(), None, None, None);
        b.id = "b".into();
        let mut m = super::Workspace::new("m".into(), None, Some("mini".into()), None);
        m.id = "m".into();
        let all = vec![a, b.clone(), m];
        assert!(super::Workspace::deletable(&all, "a"));
        assert!(!super::Workspace::deletable(&all, "m"));
        let left: Vec<_> = all.into_iter().filter(|w| w.id != "a").collect();
        assert!(!super::Workspace::deletable(&left, "b"));
        // A server's only workspace can go: nothing else keeps it.
        let mut s = super::Workspace::new("s".into(), None, Some("ssh:1".into()), None);
        s.id = "s".into();
        assert!(super::Workspace::deletable(&[left[0].clone(), s], "s"));
    }

    use super::*;

    fn thread(machine: Option<&str>, workspace: Option<&str>) -> Thread {
        let mut t = Thread::new(None, "codex".into(), "full".into());
        t.machine = machine.map(str::to_string);
        t.machine_name = machine.map(|m| format!("{m}-name"));
        t.workspace = workspace.map(str::to_string);
        t
    }

    #[test]
    fn threads_from_before_workspaces_land_in_one_per_device() {
        let mut store = Store::default();
        store.projects = vec!["/code/a".into()];
        store.threads = vec![thread(None, None), thread(Some("mini"), None)];
        store.machine = Some("mini".into());
        store.ensure_workspaces("mbp");
        assert_eq!(store.workspaces.len(), 2);
        let local = &store.workspaces[0];
        assert_eq!((local.title.as_str(), local.device.as_deref()), ("mbp", None));
        assert_eq!(local.projects, vec![PathBuf::from("/code/a")]);
        assert_eq!(store.workspaces[1].title, "mini-name");
        // It opens where new threads last ran.
        assert_eq!(store.active_workspace().unwrap().device.as_deref(), Some("mini"));
        // Running it again changes nothing.
        let before = store.workspaces.clone();
        store.ensure_workspaces("mbp");
        assert_eq!(store.workspaces, before);
    }

    #[test]
    fn a_thread_shows_in_the_workspace_it_names_on_its_device() {
        let mut store = Store::default();
        store.ensure_workspaces("mbp");
        let first = store.workspaces[0].id.clone();
        let second = Workspace::new("client".into(), None, None, None);
        let second_id = second.id.clone();
        store.workspaces.push(second);
        let mounted = Workspace::new("mini".into(), None, Some("mini".into()), None);
        let mounted_id = mounted.id.clone();
        store.workspaces.push(mounted);

        assert_eq!(store.workspace_of(&thread(None, None)).unwrap().id, first);
        assert_eq!(store.workspace_of(&thread(None, Some(&second_id))).unwrap().id, second_id);
        // A workspace of another device does not take a local thread.
        assert_eq!(store.workspace_of(&thread(None, Some(&mounted_id))).unwrap().id, first);
        // An unknown id falls back to its device's first workspace.
        assert_eq!(store.workspace_of(&thread(Some("mini"), Some("gone"))).unwrap().id, mounted_id);
        assert!(store.workspace_of(&thread(Some("other"), None)).is_none());
    }

    #[test]
    fn a_workspaces_tabs_hold_its_own_threads_only() {
        let mut store = Store::default();
        store.ensure_workspaces("mini");
        let here = store.workspaces[0].id.clone();
        let mbp = Workspace::new("mbp".into(), None, Some("mbp".into()), None);
        let mbp_id = mbp.id.clone();
        store.workspaces.push(mbp);
        let (mut mine, mut theirs) = (thread(None, None), thread(Some("mbp"), None));
        (mine.id, theirs.id) = (1, 2);
        store.threads = vec![mine, theirs];
        // A tab of mbp's thread strayed into this machine's row; 3 is not synced yet.
        use crate::chat_tabs::TabItem;
        store.tabs = vec![
            crate::chat_tabs::TabSet {
                project: None,
                workspace: Some(here),
                tabs: vec![TabItem::thread(1), TabItem::thread(2), TabItem::new_thread()],
                active: 2,
            },
            crate::chat_tabs::TabSet {
                project: None,
                workspace: Some(mbp_id),
                tabs: vec![TabItem::thread(2), TabItem::thread(3)],
                active: 0,
            },
        ];
        store.drop_foreign_tabs();
        assert_eq!(
            (store.tabs[0].tabs.clone(), store.tabs[0].active),
            (vec![TabItem::new_thread()], 0)
        );
        assert_eq!(store.tabs[1].tabs, [TabItem::thread(2)]);
    }

    #[test]
    fn older_tabs_restore_only_chats_the_desktop_can_open() {
        use crate::{bots::Chat, chat_tabs::{TabItem, TabSet}};
        let mut store = Store::default();
        let mut private = thread(None, None);
        private.bot = Some("bot".into());
        private.group = Some(Chat::default());
        let mut group = thread(None, None);
        group.group = Some(Chat { group: Some("group".into()), ..Default::default() });
        let mut member = thread(None, None);
        member.bot = private.bot.clone();
        member.member_of = Some(group.id);
        let (bot_chat, group_chat, topic) = (private.id, group.id, member.id);
        store.threads.extend([private, group, member]);
        for workspace in [Some("workspace".into()), None] {
            store.tabs.push(TabSet {
                project: None,
                workspace,
                tabs: vec![TabItem::thread(group_chat), TabItem::thread(topic), TabItem::thread(bot_chat)],
                active: 2,
            });
        }
        store.tabs.push(TabSet { project: None, workspace: None, tabs: vec![TabItem::thread(group_chat)], active: 0 });
        store.close_hidden_chat_tabs();
        for set in &store.tabs[..2] {
            assert_eq!(set.tabs, [TabItem::thread(bot_chat)]);
            assert_eq!(set.current(), Some(bot_chat));
        }
        let lone = &store.tabs[2];
        assert_eq!(lone.tabs, [TabItem::Thread(cfg!(feature = "bot-groups").then_some(group_chat))]);
        assert_eq!(lone.active, 0);
        assert_eq!(store.threads.len(), 3);
    }
}

#[cfg(test)]
mod context_tests {
    use super::*;
    use serde_json::json;

    fn ended(thread: &mut Thread, usage: Value) {
        thread.apply(AgentEvent::TurnEnded {
            turn_id: "t".into(),
            outcome: "completed".into(),
            error: None,
            error_code: None,
            usage: Some(usage),
            timing: None,
            text: None,
        });
    }

    #[test]
    fn a_claude_turn_keeps_what_it_took() {
        let mut thread = Thread::new(None, "claude".into(), "full".into());
        ended(&mut thread, json!({
            "usage": {"input_tokens": 4, "cache_creation_input_tokens": 18987,
                      "cache_read_input_tokens": 40226, "output_tokens": 283,
                      "iterations": [{"input_tokens": 2, "cache_read_input_tokens": 27673,
                                      "cache_creation_input_tokens": 3867, "output_tokens": 218}]},
            "num_turns": 2,
        }));
        let Some(ChatItem::TurnEnd { usage: Some(usage), .. }) = thread.items.last() else { panic!("no usage") };
        assert_eq!((usage.input, usage.cache_read, usage.cache_write, usage.output), (4, 40226, Some(18987), 283));
        assert_eq!(usage.requests, Some(2));
        assert_eq!(usage.context, Some(2 + 27673 + 3867 + 218));
        let rate = usage.hit_rate().unwrap();
        assert!((rate - 40226.0 / (4.0 + 40226.0 + 18987.0)).abs() < 1e-9);
    }

    fn codex(input: u64, cached: u64, output: u64) -> Value {
        json!({
            "total": {"inputTokens": input, "cachedInputTokens": cached, "outputTokens": output},
            "last": {"totalTokens": 30_000},
        })
    }

    #[test]
    fn a_codex_turn_is_what_it_added_to_the_session() {
        let mut thread = Thread::new(None, "codex".into(), "full".into());
        ended(&mut thread, codex(10_000, 2_000, 500));
        ended(&mut thread, codex(40_000, 26_000, 800));
        let usages: Vec<TurnUsage> = thread.items.iter().filter_map(|i| match i {
            ChatItem::TurnEnd { usage, .. } => *usage,
            _ => None,
        }).collect();
        assert_eq!((usages[0].input, usages[0].cache_read, usages[0].output), (8_000, 2_000, 500));
        // The second turn: 30k more input, 24k of it cached.
        assert_eq!((usages[1].input, usages[1].cache_read, usages[1].output), (6_000, 24_000, 300));
        assert_eq!(usages[1].cache_write, None);
        // A new session counts from nothing again.
        ended(&mut thread, codex(5_000, 0, 100));
        let Some(ChatItem::TurnEnd { usage: Some(last), .. }) = thread.items.last() else { panic!() };
        assert_eq!((last.input, last.output), (5_000, 100));
    }

    #[test]
    fn cumulative_usage_follows_the_native_conversation_across_handoffs_and_resets() {
        let mut thread = Thread::new(None, "codex".into(), "full".into());
        ended(&mut thread, codex(1_000, 100, 50));
        thread.switch("codex".into(), Some("another model".into()), "a".into(), "b".into());
        ended(&mut thread, codex(1_500, 200, 100));
        thread.switch("other".into(), None, "b".into(), "other".into());
        ended(&mut thread, codex(3_000, 500, 300));
        thread.switch("codex".into(), None, "other".into(), "a".into());
        ended(&mut thread, codex(4_000, 800, 400));
        thread.items.push(ChatItem::User(UserMessage { fresh: true, ..Default::default() }));
        ended(&mut thread, codex(9_000, 2_000, 650));
        ended(&mut thread, codex(10_000, 2_250, 750));
        thread.switch("other".into(), None, "a".into(), "other".into());
        ended(&mut thread, codex(4_500, 750, 400));

        let turns: Vec<_> = thread.items.iter().filter_map(|item| match item {
            ChatItem::TurnEnd { usage: Some(u), .. } => Some((u.input, u.cache_read, u.output)),
            _ => None,
        }).collect();
        assert_eq!(turns, [
            (900, 100, 50), (400, 100, 50), (2_500, 500, 300), (1_900, 600, 300),
            (7_000, 2_000, 650), (750, 250, 100), (3_750, 750, 400),
        ]);
    }

    #[test]
    fn the_turn_that_sent_everything_again_is_found() {
        let turn = |at: u64, write: u64, context: u64| ChatItem::TurnEnd {
            ms: Some(10_000),
            at: Some(at),
            usage: Some(TurnUsage {
                input: 10,
                output: 100,
                cache_read: 5_000,
                cache_write: Some(write),
                context: Some(context),
                ..Default::default()
            }),
        };
        let user = || ChatItem::User("go".into());
        let items = vec![
            user(), turn(1_000, 150_000, 150_000),
            user(), turn(1_100, 2_000, 152_000),
            // Two hours later: all of it written again.
            user(), turn(1_100 + 2 * 3600 + 10, 152_000, 153_000),
        ];
        assert_eq!(cache_miss(&items, 1), None);
        assert_eq!(cache_miss(&items, 3), None);
        assert_eq!(cache_miss(&items, 5), Some((152_000, CacheMiss::Expired { idle: 2 * 3600 })));

        // Right after a switch of model: the new one has no cache yet.
        let switched = vec![
            user(), turn(1_000, 150_000, 150_000),
            ChatItem::Handoff { from_agent: "claude".into(), from_label: "Opus".into(), to_agent: "claude".into(), to_label: "Sonnet".into() },
            user(), turn(1_200, 150_500, 151_000),
        ];
        assert_eq!(cache_miss(&switched, 4), Some((150_500, CacheMiss::Switched)));

        // A fresh task deliberately starts without the old conversation.
        // Only its next turn has a previous cache to compare against.
        let reset = vec![
            user(), turn(1_000, 150_000, 150_000),
            ChatItem::User(UserMessage { fresh: true, ..Default::default() }), turn(10_000, 151_000, 152_000),
            user(), turn(20_000, 152_000, 153_000),
        ];
        assert_eq!(cache_miss(&reset, 3), None);
        assert_eq!(cache_miss(&reset, 5), Some((152_000, CacheMiss::Expired { idle: 9_990 })));

        // A small conversation is not worth a warning.
        let small = vec![user(), turn(1_000, 5_000, 5_000), user(), turn(9_000, 5_100, 5_200)];
        assert_eq!(cache_miss(&small, 3), None);
    }

    #[test]
    fn claude_context_is_its_last_request_not_the_turns_sum() {
        // A two-request turn, as Claude Code reports it.
        let usage = json!({
            "usage": {
                "input_tokens": 4, "cache_creation_input_tokens": 18987,
                "cache_read_input_tokens": 40226, "output_tokens": 283,
                "iterations": [{"input_tokens": 2, "cache_read_input_tokens": 27673,
                                "cache_creation_input_tokens": 3867, "output_tokens": 218}],
            },
            "model_usage": {"claude-haiku-5-5": {"contextWindow": 1_000_000}},
        });
        assert_eq!(
            ContextUsage::from_turn(&usage),
            Some(ContextUsage { tokens: 2 + 27673 + 3867 + 218, window: Some(1_000_000), cache_ttl_secs: None })
        );
    }

    #[test]
    fn claude_cache_ttl_detected_from_ephemeral_fields() {
        let one_hour = json!({
            "usage": {
                "iterations": [{
                    "cache_read_input_tokens": 210_000,
                    "cache_creation": { "ephemeral_1h_input_tokens": 500 }
                }]
            }
        });
        assert_eq!(ContextUsage::from_turn(&one_hour).and_then(|c| c.cache_ttl_secs), Some(3600));

        let five_min = json!({
            "usage": {
                "iterations": [{
                    "cache_read_input_tokens": 210_000,
                    "cache_creation": { "ephemeral_5m_input_tokens": 500 }
                }]
            }
        });
        assert_eq!(ContextUsage::from_turn(&five_min).and_then(|c| c.cache_ttl_secs), Some(300));
    }

    #[test]
    fn token_counts_read_short() {
        assert_eq!(format_tokens(950), "950");
        assert_eq!(format_tokens(2_500), "2.5k");
        assert_eq!(format_tokens(48_700), "49k");
        assert_eq!(format_tokens(222_400), "222k");
        assert_eq!(format_tokens(1_000_000), "1M");
        assert_eq!(format_tokens(2_500_000), "2.5M");
    }

    #[test]
    fn codex_and_acp_contexts() {
        let codex = json!({"total": {"totalTokens": 900_000}, "last": {"totalTokens": 52_000}, "modelContextWindow": 272_000});
        assert_eq!(ContextUsage::from_turn(&codex), Some(ContextUsage { tokens: 52_000, window: Some(272_000), cache_ttl_secs: None }));
        let acp = json!({"sessionUpdate": "usage_update", "used": 8000, "size": 200_000});
        assert_eq!(ContextUsage::from_turn(&acp), Some(ContextUsage { tokens: 8000, window: Some(200_000), cache_ttl_secs: None }));
        assert_eq!(ContextUsage::from_turn(&json!({"usage": {"input_tokens": 5}})), None);
    }

    #[test]
    fn a_large_context_is_stale_once_the_cache_has_expired() {
        let mut thread = Thread::new(None, "claude".into(), "full".into());
        ended(&mut thread, json!({"usage": {"iterations": [{"cache_read_input_tokens": 250_000}]}}));
        let ended_at = thread.last_turn_at().unwrap();
        assert_eq!(thread.stale_large_context(ended_at + 60), None);
        assert_eq!(thread.stale_large_context(ended_at + CACHE_TTL_SECS), Some(250_000));

        // Proactive compaction window is [expires - IDLE_COMPACTION_LEAD_SECS, expires).
        let expires = ended_at + CACHE_TTL_SECS;
        assert!(!thread.idle_compaction_due(expires - IDLE_COMPACTION_LEAD_SECS - 1));
        assert!(thread.idle_compaction_due(expires - IDLE_COMPACTION_LEAD_SECS));
        assert!(thread.idle_compaction_due(expires - 1));
        assert!(!thread.idle_compaction_due(expires));

        // 5-minute API key cache TTL is respected dynamically.
        ended(&mut thread, json!({"usage": {"iterations": [{
            "cache_read_input_tokens": 250_000,
            "cache_creation": { "ephemeral_5m_input_tokens": 100 }
        }]}}));
        let ended_5m = thread.last_turn_at().unwrap();
        assert_eq!(thread.stale_large_context(ended_5m + 299), None);
        assert_eq!(thread.stale_large_context(ended_5m + 300), Some(250_000));
        assert!(thread.idle_compaction_due(ended_5m + 180));

        // Already compacted threads do not re-trigger compaction.
        thread.items.push(ChatItem::User("/compact".into()));
        assert_eq!(thread.stale_large_context(ended_5m + 400), None);
        assert!(!thread.idle_compaction_due(ended_5m + 180));
        thread.items.push(ChatItem::User("next question".into()));

        // A turn without usage keeps the last known size.
        ended(&mut thread, json!({}));
        assert_eq!(thread.context.map(|c| c.tokens), Some(250_000));

        // Below 200k tokens is not compacted.
        ended(&mut thread, json!({"usage": {"iterations": [{"cache_read_input_tokens": 150_000}]}}));
        assert_eq!(thread.stale_large_context(ended_at + 10 * CACHE_TTL_SECS), None);

        // Another agent's context is not this one's.
        ended(&mut thread, json!({"usage": {"iterations": [{"cache_read_input_tokens": 250_000}]}}));
        thread.switch("codex".into(), None, "Claude".into(), "Codex".into());
        assert_eq!(thread.context, None);
    }

    #[test]
    fn manual_unarchive_exempts_until_next_message() {
        let mut thread = Thread::new(None, "claude".into(), "full".into());
        thread.mark_settled(true, 1000);
        assert!(thread.settled);
        assert_eq!(thread.settled_at, Some(1000));
        assert!(!thread.auto_archive_exempt);

        thread.mark_settled(false, 2000);
        assert!(!thread.settled);
        assert_eq!(thread.settled_at, None);
        assert!(thread.auto_archive_exempt);

        assert!(!thread.resume_from_message());
        assert!(!thread.auto_archive_exempt);

        thread.mark_settled(true, 3000);
        assert!(thread.resume_from_message());
        assert!(!thread.settled);
        assert_eq!(thread.settled_at, None);
        assert!(!thread.auto_archive_exempt);
    }
}

#[cfg(test)]
mod other_devices_tests {
    use super::*;

    #[test]
    fn nothing_of_another_device_is_kept_here() {
        let _turn = crate::live::lock_test_feed();
        let path = std::env::temp_dir().join(format!("codeany-other-devices-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let thread = |id: u64, machine: Option<&str>| {
            let mut t = Thread::new(None, "claude".into(), "full".into());
            t.id = id;
            t.machine = machine.map(str::to_string);
            t.items.push(ChatItem::Assistant("hi".into()));
            t
        };
        let (mine, theirs, server) = (thread(1, None), thread(2, Some("dev_mini")), thread(3, Some("ssh:box")));
        let workspace = |device: Option<&str>| Workspace::new("w".into(), None, device.map(str::to_string), None);

        // A former version kept another device's thread and workspace.
        let db = Db::open(&path).unwrap();
        db.save_threads(&[mine.clone(), theirs.clone(), server.clone()]).unwrap();
        db.set_setting("workspaces", &vec![workspace(None), workspace(Some("dev_mini")), workspace(Some("ssh:box"))]);
        drop(db);

        // Opened again: they are not shown, and the next save drops them.
        let db = Db::open(&path).unwrap();
        let mut store = Store { threads: db.load_threads(), workspaces: db.setting("workspaces").unwrap(), db: Some(db), ..Default::default() };
        store.drop_other_devices();
        let ids: Vec<u64> = store.threads.iter().map(|t| t.id).collect();
        assert!(ids.contains(&mine.id) && ids.contains(&server.id) && !ids.contains(&theirs.id));
        assert_eq!(store.workspaces.len(), 2);

        // Shown again while it is connected: still never saved.
        store.threads.push(theirs.clone());
        store.workspaces.push(workspace(Some("dev_mini")));
        store.save();
        let db = Db::open(&path).unwrap();
        let saved: Vec<u64> = db.load_threads().iter().map(|t| t.id).collect();
        assert!(saved.contains(&mine.id) && saved.contains(&server.id) && !saved.contains(&theirs.id));
        let workspaces: Vec<Workspace> = db.setting("workspaces").unwrap();
        assert!(workspaces.iter().all(|w| w.device.as_deref() != Some("dev_mini")));
        assert_eq!(workspaces.len(), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn empty_ordinary_threads_are_not_persisted_and_are_dropped_on_load() {
        let _turn = crate::live::lock_test_feed();
        let path = std::env::temp_dir().join(format!("codeany-empty-threads-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let mut real = Thread::new(None, "claude".into(), "full".into());
        real.id = 101;
        real.items.push(ChatItem::User("hello".into()));

        let mut ghost = Thread::new(None, "antigravity".into(), "full".into());
        ghost.id = 102;
        ghost.title = "failed first turn".into();

        let mut bot_chat = Thread::new(None, "claude".into(), "full".into());
        bot_chat.id = 103;
        bot_chat.bot = Some("bot_1".into());
        bot_chat.group = Some(crate::bots::Chat::default());

        // Legacy DB already has an empty ordinary thread row.
        let db = Db::open(&path).unwrap();
        db.save_threads(&[real.clone(), ghost.clone(), bot_chat.clone()]).unwrap();
        drop(db);

        let db = Db::open(&path).unwrap();
        let mut store = Store { threads: db.load_threads(), db: Some(db), ..Default::default() };
        assert!(store.drop_empty_threads());
        assert!(!store.drop_empty_threads());
        let ids: Vec<u64> = store.threads.iter().map(|t| t.id).collect();
        assert!(ids.contains(&real.id) && ids.contains(&bot_chat.id) && !ids.contains(&ghost.id));

        // Even if an empty ordinary thread is in memory (e.g. pending first turn),
        // Store::save() does not write it to SQLite.
        store.threads.push(ghost.clone());
        store.save();
        let db = Db::open(&path).unwrap();
        let saved: Vec<u64> = db.load_threads().iter().map(|t| t.id).collect();
        assert!(saved.contains(&real.id) && saved.contains(&bot_chat.id) && !saved.contains(&ghost.id));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn remote_bots_map_to_their_devices_workspaces_and_stay_off_disk() {
        let _turn = crate::live::lock_test_feed();
        let path = std::env::temp_dir().join(format!("codeany-remote-bots-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let local_ws = Workspace::new("Here".into(), None, None, None);
        let remote_ws_1 = Workspace::new("Mini 1".into(), None, Some("dev_mini".into()), Some("Mini".into()));
        let remote_ws_2 = Workspace::new("Mini 2".into(), None, Some("dev_mini".into()), Some("Mini".into()));

        let local_bot = crate::bots::Bot::new("Local".into(), "🤖".into(), "claude".into(), "edit".into());
        let mut remote_bot = crate::bots::Bot::new("Remote".into(), "🦊".into(), "codex".into(), "edit".into());
        remote_bot.device = Some("dev_mini".into());
        remote_bot.workspace = Some(remote_ws_2.id.clone());
        let mut remote_bot_default = crate::bots::Bot::new("Fallback".into(), "🦉".into(), "codex".into(), "edit".into());
        remote_bot_default.device = Some("dev_mini".into());

        let db = Db::open(&path).unwrap();
        let store = Store {
            workspaces: vec![local_ws.clone(), remote_ws_1.clone(), remote_ws_2.clone()],
            bots: vec![local_bot.clone(), remote_bot.clone(), remote_bot_default.clone()],
            db: Some(db),
            ..Default::default()
        };

        // Each bot resolves only within its own device's workspaces.
        assert_eq!(store.bot_workspace(&local_bot).map(|w| w.id.as_str()), Some(local_ws.id.as_str()));
        assert_eq!(store.bot_workspace(&remote_bot).map(|w| w.id.as_str()), Some(remote_ws_2.id.as_str()));
        assert_eq!(store.bot_workspace(&remote_bot_default).map(|w| w.id.as_str()), Some(remote_ws_1.id.as_str()));

        // Saving persists only this device's bots, never mirrored remote ones.
        store.save();
        let db = Db::open(&path).unwrap();
        let saved_bots: Vec<crate::bots::Bot> = db.setting("bots").unwrap_or_default();
        assert_eq!(saved_bots.len(), 1);
        assert_eq!(saved_bots[0].id, local_bot.id);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn isolation_migration_clears_only_local_isolated_native_ids_and_seen() {
        let mut local = Thread::new(None, "codex".into(), "edit".into());
        local.native_ids.insert("codex".into(), "old-codex-thread".into());
        local.native_ids.insert("gemini".into(), "keep-gemini".into());
        local.seen.insert("codex".into(), 4);
        local.seen.insert("gemini".into(), 4);

        let mut remote = Thread::new(None, "codex".into(), "edit".into());
        remote.machine = Some("dev_mini".into());
        remote.native_ids.insert("codex".into(), "remote-codex".into());
        remote.seen.insert("codex".into(), 2);

        let mut threads = vec![local, remote];
        let changed = clear_legacy_isolated_native_ids(&mut threads, |agent| agent == "codex");
        assert!(changed);
        assert!(!threads[0].native_ids.contains_key("codex"));
        assert!(!threads[0].seen.contains_key("codex"));
        assert_eq!(threads[0].native_ids.get("gemini").map(String::as_str), Some("keep-gemini"));
        assert_eq!(threads[0].seen.get("gemini"), Some(&4));
        // Remote threads stay untouched on this device.
        assert_eq!(threads[1].native_ids.get("codex").map(String::as_str), Some("remote-codex"));
        assert_eq!(threads[1].seen.get("codex"), Some(&2));
        // Running again is a no-op.
        assert!(!clear_legacy_isolated_native_ids(&mut threads, |agent| agent == "codex"));
    }

    #[test]
    fn split_execution_runtime_switching_and_native_keys() {
        let mut t = Thread::new(Some(PathBuf::from("/code/app")), "claude".into(), "full".into());
        assert!(!t.is_split_execution());
        assert_eq!(t.effective_agent_machine(), None);
        assert_eq!(t.native_session_key(), "claude");

        t.items.push(ChatItem::User("hello".into()));
        t.effort = Some("high".into());
        t.switch_runtime(
            "claude".into(),
            Some("claude-opus".into()),
            Some("dev_win".into()),
            Some("win-remote".into()),
            "Claude".into(),
            "Claude Opus @ win-remote".into(),
        );
        assert!(t.is_split_execution());
        assert_eq!(t.effective_agent_machine().as_deref(), Some("dev_win"));
        assert_eq!(t.native_session_key(), "claude@dev_win");
        assert!(t.effort.is_none());
        assert!(matches!(t.items.last(), Some(ChatItem::Handoff { to_label, .. }) if to_label == "Claude Opus @ win-remote"));

        // describe_tool normalizes mcp__codeany_workspace__* cleanly.
        let (title, detail, path) = describe_tool(
            "mcp__codeany_workspace__Edit",
            &serde_json::json!({ "file_path": "src/main.rs" }),
        );
        assert_eq!(title, "Edit");
        assert_eq!(detail.as_deref(), Some("src/main.rs"));
        assert_eq!(path, Some(PathBuf::from("src/main.rs")));

        // UserMessage::from_prompt strips remote-workspace briefing cleanly.
        let prompt = "<codeany-remote-workspace>\ninfo\n</codeany-remote-workspace>\n\nfix bug";
        assert_eq!(UserMessage::from_prompt(prompt).text, "fix bug");
    }
}
