//! Shared detection for interactive inline turn cards (connector OAuth connect
//! cards, Browser / Computer Use setup cards, and choice/question cards).
//!
//! Used by both `hub` (to pause an active agent turn cleanly the moment a card
//! requires user action) and the desktop UI (to render those cards), so both
//! always agree on when user action is required.

use std::collections::HashMap;

use agl::protocol::QuestionItem;
use serde_json::Value;

use crate::threads::{ChatItem, ToolStatus};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceOption {
    /// Original label shown in the prompt, e.g. `"1"`, `"2"`, `"A"`.
    pub key: String,
    /// Display text with leading key and `(Recommended)` markers stripped.
    pub text: String,
    /// Optional verbatim option label (used when replying to native agent
    /// `QuestionRequest` RPCs such as Claude `AskUserQuestion` or Codex `requestUserInput`).
    pub raw_label: Option<String>,
    /// Optional subtitle/explanation for this option.
    pub description: Option<String>,
    /// Whether this option was marked recommended.
    pub recommended: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceQuestion {
    /// Optional native question id/key (for `session.answer` replies).
    pub id: Option<String>,
    /// Optional short section chip (e.g. Claude `header` / Codex `header`).
    pub header: Option<String>,
    pub prompt: String,
    pub options: Vec<ChoiceOption>,
    pub multi_select: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceCardData {
    /// Optional markdown intro before the first question.
    pub prefix_markdown: String,
    /// Optional markdown outro after the last question's options.
    pub suffix_markdown: String,
    /// One or more questions with selectable options.
    pub questions: Vec<ChoiceQuestion>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ChoiceAnswer {
    /// Selected option indices (0-based) for this question.
    pub selected: Vec<usize>,
    /// Optional free-text "Other" answer for this question.
    pub custom: String,
}

impl ChoiceAnswer {
    pub fn is_answered(&self) -> bool {
        !self.selected.is_empty() || !self.custom.trim().is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectorCardData {
    pub session_id: String,
    pub connector: String,
    pub title: String,
    pub avatar_url: String,
    pub connect_url: String,
    pub tool_status: Option<ConnectorCardStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectorCardStatus {
    Waiting,
    Connected { account: Option<String>, add_url: Option<String> },
    Cancelled,
    Expired,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutomationSetupCard {
    MacOsPermissions {
        missing_accessibility: bool,
        missing_screen_recording: bool,
    },
    ComputerUseDisabled,
    BrowserSetupRequired {
        extension_connected: bool,
    },
}

fn bare_tool_name(title: &str) -> &str {
    let tail = title
        .trim()
        .rsplit("__")
        .next()
        .unwrap_or(title)
        .rsplit(':')
        .next()
        .unwrap_or(title)
        .rsplit('/')
        .next()
        .unwrap_or(title)
        .trim();
    for prefix in [
        "mcp_codeany_automation_",
        "mcp_codeany_tasks_",
        "codeany_automation_",
        "codeany_tasks_",
    ] {
        if let Some(rest) = tail.strip_prefix(prefix) {
            return rest;
        }
    }
    tail
}

/// Check whether a shell command string invokes the `codeany` CLI with `subcommand`
/// (e.g. `codeany browser ...`, `/Applications/CodeAny.app/.../codeany connectors ...`)
/// at an actual command position — never matching `rg`, `grep`, `cat`, or `cargo test`
/// inspecting source code that happens to mention those words.
fn is_codeany_cli_command(detail: Option<&str>, subcommand: &str) -> bool {
    let Some(raw) = detail else {
        return false;
    };
    let tokens = shell_tokens(raw);
    let mut at_cmd = true;
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        if matches!(tok.as_str(), ";" | "&&" | "||" | "|" | "&" | "(" | "\n") {
            at_cmd = true;
            i += 1;
            continue;
        }
        // Unwrap nested shell strings like `zsh -lc '/path/codeany browser status'`
        if matches!(tok.as_str(), "-c" | "-lc" | "-ic")
            && let Some(inner) = tokens.get(i + 1)
            && is_codeany_cli_command(Some(inner), subcommand)
        {
            return true;
        }
        if at_cmd {
            // Skip env assignments like `CODEANY_HOME=/Users/me/.codeany-dev` or wrapper keywords.
            let is_env_assignment = tok.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
            if is_env_assignment
                || matches!(tok.as_str(), "env" | "exec" | "command" | "nohup" | "time")
            {
                i += 1;
                continue;
            }
            if is_codeany_exe(tok)
                && tokens
                    .get(i + 1)
                    .is_some_and(|next| next.eq_ignore_ascii_case(subcommand))
            {
                return true;
            }
            at_cmd = false;
        }
        i += 1;
    }
    false
}

fn is_codeany_exe(token: &str) -> bool {
    let trimmed = token.trim_matches(|c| c == '\'' || c == '"');
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    base.eq_ignore_ascii_case("codeany") || base.eq_ignore_ascii_case("codeany.exe")
}

/// Lightweight shell tokenizer that separates command delimiters (`;`, `&&`, `||`, `|`, `&`, `(`, `\n`)
/// and respects single/double quotes without failing on malformed quotes.
fn shell_tokens(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = input.chars().peekable();
    let mut quote: Option<char> = None;

    let flush = |cur: &mut String, out: &mut Vec<String>| {
        if !cur.is_empty() {
            out.push(std::mem::take(cur));
        }
    };

    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else if c == q {
                quote = None;
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            '\n' => {
                flush(&mut cur, &mut out);
                out.push("\n".into());
            }
            c if c.is_whitespace() => flush(&mut cur, &mut out),
            ';' | '(' | ')' => {
                flush(&mut cur, &mut out);
                out.push(c.to_string());
            }
            '&' | '|' => {
                flush(&mut cur, &mut out);
                if chars.peek() == Some(&c) {
                    chars.next();
                    out.push(format!("{c}{c}"));
                } else {
                    out.push(c.to_string());
                }
            }
            _ => cur.push(c),
        }
    }
    flush(&mut cur, &mut out);
    out
}

pub fn is_browser_tool(title: &str, detail: Option<&str>) -> bool {
    let bare = bare_tool_name(title);
    bare == "Browser"
        || bare == "codeany_browser"
        || bare.starts_with("browser_")
        || is_codeany_cli_command(detail, "browser")
}

pub fn is_computer_tool(title: &str, detail: Option<&str>) -> bool {
    let bare = bare_tool_name(title);
    bare == "Computer"
        || bare == "codeany_computer"
        || bare.starts_with("computer_")
        || is_codeany_cli_command(detail, "computer")
}

pub fn is_connector_tool(title: &str, detail: Option<&str>) -> bool {
    let bare = bare_tool_name(title);
    matches!(
        bare,
        "connect_connector" | "wait_for_connector" | "list_connectors" | "connector_access"
    ) || is_codeany_cli_command(detail, "connectors")
        || is_codeany_cli_command(detail, "connector")
}

pub fn parse_embedded_json(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && val.is_object()
    {
        return Some(val);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<Value>(&trimmed[start..=end])
        .ok()
        .filter(|v| v.is_object())
}

/// Extract one or more JSON objects embedded inside a tool's text output (handles
/// both single pretty-printed JSON and multiple JSON objects from chained shell commands).
pub fn extract_embedded_jsons(raw: &str) -> Vec<Value> {
    if let Some(one) = parse_embedded_json(raw) {
        return vec![one];
    }
    let mut out = Vec::new();
    let mut rest = raw;
    while let Some(pos) = rest.find('{') {
        let slice = &rest[pos..];
        let mut de = serde_json::Deserializer::from_str(slice).into_iter::<Value>();
        if let Some(Ok(val)) = de.next() {
            let consumed = de.byte_offset().max(1);
            if val.is_object() {
                out.push(val);
            }
            rest = &slice[consumed..];
        } else {
            rest = &slice[1..];
        }
    }
    out
}

/// Extract interactive Connany connect cards from a turn's tool outputs
/// (supports both `connect_connector` MCP tool and `codeany connectors connect` CLI).
pub fn extract_connector_cards(items: &[ChatItem], work: &[usize]) -> Vec<ConnectorCardData> {
    let mut cards: Vec<ConnectorCardData> = Vec::new();
    for &ix in work {
        let Some(ChatItem::Tool {
            title,
            detail,
            output: Some(output),
            ..
        }) = items.get(ix)
        else {
            continue;
        };
        if !is_connector_tool(title, detail.as_deref()) {
            continue;
        }
        for val in extract_embedded_jsons(output) {
            // Connect session result: has session_id + connector + connect_url.
            if let (Some(sid), Some(connector), Some(url)) = (
                val["session_id"].as_str().filter(|s| !s.is_empty()),
                val["connector"].as_str().filter(|s| !s.is_empty()),
                val["connect_url"]
                    .as_str()
                    .filter(|u| u.starts_with("https://") || u.starts_with("http://")),
            ) {
                let title = val["title"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| crate::connany::pretty_connector_title(connector));
                let avatar_url = val["avatar_url"].as_str().unwrap_or("").to_string();
                if let Some(existing) = cards.iter_mut().find(|c| c.session_id == sid) {
                    existing.connect_url = url.to_string();
                    if !avatar_url.is_empty() {
                        existing.avatar_url = avatar_url;
                    }
                } else {
                    cards.push(ConnectorCardData {
                        session_id: sid.to_string(),
                        connector: connector.to_string(),
                        title,
                        avatar_url,
                        connect_url: url.to_string(),
                        tool_status: None,
                    });
                }
                continue;
            }
            // Wait result: updates the latest card for that connector.
            if let (Some(status), Some(connector)) = (
                val["status"].as_str(),
                val["connector"].as_str().filter(|s| !s.is_empty()),
            ) {
                let parsed = match status {
                    "connected" => Some(ConnectorCardStatus::Connected {
                        account: val["connection"]["account"].as_str().map(str::to_string),
                        add_url: val["add_url"]
                            .as_str()
                            .filter(|u| !u.is_empty())
                            .map(str::to_string),
                    }),
                    "expired" => Some(ConnectorCardStatus::Expired),
                    "failed" => Some(ConnectorCardStatus::Failed(
                        val["error_code"]
                            .as_str()
                            .unwrap_or("authorization failed")
                            .to_string(),
                    )),
                    _ => None,
                };
                if let Some(parsed) = parsed
                    && let Some(card) = cards.iter_mut().rev().find(|c| c.connector == connector)
                {
                    card.tool_status = Some(parsed);
                }
            }
        }
    }
    cards
}

/// Extract interactive Browser / Computer Use setup cards from a turn's tool outputs.
pub fn extract_automation_setup_cards(items: &[ChatItem], work: &[usize]) -> Vec<AutomationSetupCard> {
    let mut missing_ax = false;
    let mut missing_sr = false;
    let mut cu_disabled = false;
    let mut browser_setup = false;
    let mut browser_ext_connected = false;
    let mut browser_succeeded = false;

    for &ix in work {
        let Some(ChatItem::Tool {
            title,
            detail,
            output: Some(output),
            status,
            ..
        }) = items.get(ix)
        else {
            continue;
        };
        let is_computer = is_computer_tool(title, detail.as_deref());
        let is_browser = is_browser_tool(title, detail.as_deref());
        if !is_computer && !is_browser {
            continue;
        }
        if is_computer {
            if output.contains("permission_missing: accessibility") {
                missing_ax = true;
            }
            if output.contains("permission_missing: screen_recording") {
                missing_sr = true;
            }
            if output.contains("computer_use_disabled") {
                cu_disabled = true;
            }
        }
        if is_browser {
            if output.contains("extension_not_connected") {
                browser_setup = true;
                browser_ext_connected = false;
            }
            if output.contains("browser_use_disabled") {
                browser_setup = true;
                browser_ext_connected = true;
            }
            if output.contains("headless_browser_disabled") {
                browser_setup = true;
            }
            // Plain-text CLI browser output (without `--json`) reports `url: ...  mode: user|headless`.
            if *status == ToolStatus::Done
                && (output.contains("  mode: user") || output.contains("  mode: headless"))
            {
                browser_succeeded = true;
            }
        }
        for val in extract_embedded_jsons(output) {
            if is_computer
                && val.get("accessibility").is_some()
                && val.get("screen_recording").is_some()
                && val["supported"].as_bool().unwrap_or(true)
            {
                if val["accessibility"].as_bool() == Some(false) {
                    missing_ax = true;
                }
                if val["screen_recording"].as_bool() == Some(false) {
                    missing_sr = true;
                }
                if val["enabled"].as_bool() == Some(false) && !missing_ax && !missing_sr {
                    cu_disabled = true;
                }
            }
            if is_browser {
                // `codeany browser status --json` / `codeany_browser { action: "status" }`
                if let Some(ext_conn) = val["extension_connected"].as_bool() {
                    let enabled = val["enabled"].as_bool().unwrap_or(false);
                    let headless_enabled = val["headless_enabled"].as_bool().unwrap_or(false);
                    let headless_available = val["headless_available"].as_bool().unwrap_or(false);
                    let default_mode = val["default_mode"].as_str().unwrap_or("");
                    let user_ready = ext_conn && enabled;
                    let headless_ready = (headless_enabled && headless_available)
                        || (default_mode == "headless" && headless_available);
                    if !user_ready && !headless_ready {
                        browser_setup = true;
                        browser_ext_connected = ext_conn;
                    }
                }
                // Suppress browser setup card if a browser action actually succeeded in this turn
                // (in either user extension mode or headless Chromium mode).
                if *status == ToolStatus::Done
                    && matches!(val["mode"].as_str(), Some("user" | "headless"))
                {
                    browser_succeeded = true;
                }
            }
        }
    }

    let mut cards = Vec::new();
    if missing_ax || missing_sr {
        cards.push(AutomationSetupCard::MacOsPermissions {
            missing_accessibility: missing_ax,
            missing_screen_recording: missing_sr,
        });
    } else if cu_disabled {
        cards.push(AutomationSetupCard::ComputerUseDisabled);
    }
    if browser_setup && !browser_succeeded {
        cards.push(AutomationSetupCard::BrowserSetupRequired {
            extension_connected: browser_ext_connected,
        });
    }
    cards
}

/// Whether a single finished tool call produces an interactive card that
/// requires the user to authorize or configure something before the agent
/// should continue.
pub fn tool_requires_user_pause(title: &str, detail: Option<&str>, output: &str, ok: bool) -> bool {
    if output.trim().is_empty() {
        return false;
    }
    let items = [ChatItem::Tool {
        id: String::new(),
        title: title.to_string(),
        detail: detail.map(str::to_string),
        path: None,
        output: Some(output.to_string()),
        status: if ok { ToolStatus::Done } else { ToolStatus::Failed },
        code: None,
        images: Vec::new(),
    }];
    let connector_pending = extract_connector_cards(&items, &[0])
        .iter()
        .any(|c| c.tool_status.is_none());
    if connector_pending {
        return true;
    }
    !extract_automation_setup_cards(&items, &[0]).is_empty()
}

/// Whether `items` contains any interactive connector or automation setup card.
pub fn has_interactive_card(items: &[ChatItem]) -> bool {
    let ixs: Vec<usize> = (0..items.len()).collect();
    !extract_connector_cards(items, &ixs).is_empty()
        || !extract_automation_setup_cards(items, &ixs).is_empty()
}

const MAX_CHOICE_OPTIONS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OptionKeyStyle {
    /// `[1]`, `- [1]`, `* [A]` (Antigravity `ask_question` headless fallback).
    BracketedNumber,
    BracketedLetter,
}

struct ParsedOptionLine {
    style: OptionKeyStyle,
    /// 1-based ordinal (`1` for `1`/`A`, `2` for `2`/`B`, ...).
    ordinal: usize,
    key: String,
    text: String,
    recommended: bool,
}

fn strip_markdown_emphasis_wrapper(s: &str) -> &str {
    let s = s.trim();
    for delim in ["**", "__"] {
        if let Some(inner) = s.strip_prefix(delim).and_then(|r| r.strip_suffix(delim)) {
            let inner = inner.trim();
            if !inner.is_empty() && !inner.contains(delim) {
                return inner;
            }
        }
    }
    s
}

fn clean_question_prompt(line: &str) -> String {
    let mut s = line.trim();
    // Strip markdown heading prefixes like `### Question?`
    while let Some(rest) = s.strip_prefix('#') {
        s = rest.trim_start();
    }
    // Strip leading quote marker if any.
    if let Some(rest) = s.strip_prefix('>') {
        s = rest.trim_start();
    }
    strip_markdown_emphasis_wrapper(s).trim().to_string()
}

fn strip_recommended_marker(raw: &str) -> (String, bool) {
    let mut s = raw.trim().to_string();
    let mut recommended = false;

    const PREFIXES: &[&str] = &[
        "(recommended)",
        "（recommended）",
        "[recommended]",
        "**(recommended)**",
        "**recommended**",
        "(推荐)",
        "（推荐）",
        "[推荐]",
        "**(推荐)**",
        "**（推荐）**",
        "**推荐**",
        "⭐",
    ];
    loop {
        let lower = s.to_lowercase();
        let mut matched = false;
        for prefix in PREFIXES {
            if lower.starts_with(prefix) {
                let cut = prefix.len();
                if s.is_char_boundary(cut) {
                    s = s[cut..]
                        .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '：' | '-' | '—'))
                        .to_string();
                    recommended = true;
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            break;
        }
    }

    const SUFFIXES: &[&str] = &[
        "(recommended)",
        "（recommended）",
        "[recommended]",
        "**(recommended)**",
        "(推荐)",
        "（推荐）",
        "[推荐]",
        "**(推荐)**",
        "**（推荐）**",
    ];
    loop {
        let lower = s.to_lowercase();
        let mut matched = false;
        for suffix in SUFFIXES {
            if lower.ends_with(suffix) {
                let cut = s.len().saturating_sub(suffix.len());
                if s.is_char_boundary(cut) {
                    s = s[..cut].trim_end().to_string();
                    recommended = true;
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            break;
        }
    }

    (s.trim().to_string(), recommended)
}

fn parse_option_line(line: &str) -> Option<ParsedOptionLine> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    // Optional leading markdown bullet (`- `, `* `, `• `, `+ `).
    let after_bullet = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("• "))
        .or_else(|| trimmed.strip_prefix("+ "))
        .map(str::trim_start)
        .unwrap_or(trimmed);

    // Unwrap bold key prefix like `**[1]** foo` or `**1.** foo`
    let (candidate, _) = if let Some(rest) = after_bullet.strip_prefix("**") {
        if let Some(close) = rest.find("**") {
            let key_part = &rest[..close];
            let tail = rest[close + 2..].trim_start();
            if key_part.len() <= 5 && !tail.is_empty() {
                (format!("{key_part} {tail}"), true)
            } else {
                (after_bullet.to_string(), false)
            }
        } else {
            (after_bullet.to_string(), false)
        }
    } else {
        (after_bullet.to_string(), false)
    };
    let s = candidate.as_str();

    // Only match explicit bracketed `[1] ...` or `[A] ...` options (avoid markdown links `[1](url)` and checkboxes `[x]`).
    // Plain `1. ...` / `A. ...` Markdown lists are intentionally NOT heuristically converted to choice cards.
    if let Some(rest) = s.strip_prefix('[')
        && let Some(close) = rest.find(']')
    {
        let key = &rest[..close];
        let after = &rest[close + 1..];
        if !after.starts_with('(') {
            let after_trimmed = after.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '.' | ')' | ':' | '：' | '、'));
            if !after_trimmed.is_empty() && key.len() == 1 {
                let ch = key.chars().next()?;
                if ('1'..='8').contains(&ch) {
                    let (text, recommended) = strip_recommended_marker(after_trimmed);
                    if !text.is_empty() {
                        return Some(ParsedOptionLine {
                            style: OptionKeyStyle::BracketedNumber,
                            ordinal: (ch as u8 - b'0') as usize,
                            key: ch.to_string(),
                            text,
                            recommended,
                        });
                    }
                } else if ('A'..='H').contains(&ch) {
                    let (text, recommended) = strip_recommended_marker(after_trimmed);
                    if !text.is_empty() {
                        return Some(ParsedOptionLine {
                            style: OptionKeyStyle::BracketedLetter,
                            ordinal: (ch as u8 - b'A' + 1) as usize,
                            key: ch.to_string(),
                            text,
                            recommended,
                        });
                    }
                }
            }
        }
    }

    None
}

fn prompt_is_multi_select(prompt: &str) -> bool {
    let lower = prompt.to_lowercase();
    const CUES: &[&str] = &[
        "多选",
        "一个或多个",
        "一项或多项",
        "multi-select",
        "multiselect",
        "select all",
        "choose all",
        "multiple choice",
        "pick all",
        "select multiple",
    ];
    CUES.iter().any(|cue| lower.contains(cue))
}

fn option_looks_like_question(text: &str) -> bool {
    let trimmed = text.trim().trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '*' | '_' | '"' | '\'' | '”' | '’' | '」' | '』')
    });
    trimmed.ends_with('?') || trimmed.ends_with('？')
}

/// Parse an assistant message that uses Antigravity's explicit bracketed
/// `ask_question` headless fallback (`- [1] (Recommended) ...` / `- [2] ...`)
/// into an interactive [`ChoiceCardData`].
///
/// Ordinary numbered/lettered Markdown lists (`1. ...`, `A. ...`) are never
/// converted into choice cards; structured questions come from native agent
/// [`AgentEvent::QuestionRequest`] events or explicit ```` ```codeany-ui ```` blocks.
pub fn extract_choice_card_from_text(text: &str) -> Option<ChoiceCardData> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() < 2 {
        return None;
    }

    // Track fenced code blocks so numbered examples inside code are ignored.
    let mut in_fence = vec![false; lines.len()];
    let mut fence_delim: Option<char> = None;
    for (i, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        if let Some(delim) = fence_delim {
            in_fence[i] = true;
            if (delim == '`' && t.starts_with("```")) || (delim == '~' && t.starts_with("~~~")) {
                fence_delim = None;
            }
        } else if t.starts_with("```") {
            in_fence[i] = true;
            fence_delim = Some('`');
        } else if t.starts_with("~~~") {
            in_fence[i] = true;
            fence_delim = Some('~');
        }
    }

    struct RawBlock {
        prompt_line: Option<usize>,
        start_line: usize,
        end_line: usize,
        question: ChoiceQuestion,
    }

    let mut blocks: Vec<RawBlock> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if in_fence[i] {
            i += 1;
            continue;
        }
        let Some(first_opt) = parse_option_line(lines[i]) else {
            i += 1;
            continue;
        };
        if first_opt.ordinal != 1 {
            i += 1;
            continue;
        }

        let style = first_opt.style;
        let opts_start = i;
        let mut options = vec![ChoiceOption {
            key: first_opt.key,
            text: first_opt.text,
            raw_label: None,
            description: None,
            recommended: first_opt.recommended,
        }];
        let mut expected_ord = 2usize;
        let mut last_opt_line = i;
        let mut j = i + 1;

        while j < lines.len() && !in_fence[j] {
            let line = lines[j];
            if line.trim().is_empty() {
                // Allow a single blank line between options if the next non-blank line continues the sequence.
                let mut k = j + 1;
                while k < lines.len() && lines[k].trim().is_empty() {
                    k += 1;
                }
                if k < lines.len()
                    && !in_fence[k]
                    && let Some(next_opt) = parse_option_line(lines[k])
                    && next_opt.style == style
                    && next_opt.ordinal == expected_ord
                {
                    j = k;
                    continue;
                }
                break;
            }

            if let Some(next_opt) = parse_option_line(line)
                && next_opt.style == style
                && next_opt.ordinal == expected_ord
            {
                if options.len() >= MAX_CHOICE_OPTIONS {
                    // Too many items: treat as non-choice list and abort this block.
                    options.clear();
                    break;
                }
                options.push(ChoiceOption {
                    key: next_opt.key,
                    text: next_opt.text,
                    raw_label: None,
                    description: None,
                    recommended: next_opt.recommended,
                });
                expected_ord += 1;
                last_opt_line = j;
                j += 1;
                continue;
            }

            // Indented continuation line of the current option (e.g. wrapped description).
            let is_indented = line.starts_with("  ") || line.starts_with('\t');
            if is_indented && parse_option_line(line).is_none() {
                if let Some(last) = options.last_mut() {
                    let cont = line.trim();
                    if !cont.is_empty() {
                        last.text.push(' ');
                        last.text.push_str(cont);
                        last_opt_line = j;
                    }
                }
                j += 1;
                continue;
            }

            break;
        }

        if options.len() >= 2 {
            // Find the question prompt line immediately preceding `opts_start`,
            // without crossing into an earlier parsed block or a fenced code block.
            let min_line = blocks.last().map_or(0, |b| b.end_line + 1);
            let mut prompt_line = None;
            let mut p = opts_start;
            while p > min_line {
                p -= 1;
                if in_fence[p] {
                    break;
                }
                if !lines[p].trim().is_empty() {
                    let candidate = lines[p].trim();
                    // Do not steal markdown table rows or horizontal rules as a prompt.
                    if !candidate.starts_with('|') && !candidate.chars().all(|c| matches!(c, '-' | '*' | '_' | ' ')) {
                        prompt_line = Some(p);
                    }
                    break;
                }
            }

            let prompt = prompt_line
                .map(|idx| clean_question_prompt(lines[idx]))
                .unwrap_or_default();
            let all_options_are_questions = options.iter().all(|o| option_looks_like_question(&o.text));
            if !all_options_are_questions {
                let block_start = prompt_line.unwrap_or(opts_start);
                let multi_select = prompt_is_multi_select(&prompt);
                blocks.push(RawBlock {
                    prompt_line,
                    start_line: block_start,
                    end_line: last_opt_line,
                    question: ChoiceQuestion {
                        id: None,
                        header: None,
                        prompt,
                        options,
                        multi_select,
                    },
                });
                i = last_opt_line + 1;
                continue;
            }
        }

        i = j.max(i + 1);
    }

    if blocks.is_empty() {
        return None;
    }

    // Keep a contiguous run of question blocks (no substantial unrelated prose
    // between them) anchored at the last block so we never swallow an earlier
    // unrelated numbered list.
    let mut run_start = blocks.len() - 1;
    while run_start > 0 {
        let prev_end = blocks[run_start - 1].end_line;
        let curr_start = blocks[run_start].start_line;
        let gap_has_prose = (prev_end + 1..curr_start).any(|idx| !lines[idx].trim().is_empty());
        if gap_has_prose {
            break;
        }
        run_start -= 1;
    }
    let selected_blocks = &blocks[run_start..];
    let first_line = selected_blocks.first()?.start_line;
    let last_line = selected_blocks.last()?.end_line;

    let prefix_markdown = lines[..first_line].join("\n").trim().to_string();
    let suffix_markdown = lines[last_line + 1..].join("\n").trim().to_string();
    let questions = selected_blocks.iter().map(|b| b.question.clone()).collect();

    Some(ChoiceCardData {
        prefix_markdown,
        suffix_markdown,
        questions,
    })
}

/// Build a [`ChoiceCardData`] from native protocol [`QuestionItem`]s
/// (Claude `AskUserQuestion`, Codex `item/tool/requestUserInput`, etc.).
pub fn choice_card_from_questions(items: &[QuestionItem]) -> ChoiceCardData {
    let questions = items
        .iter()
        .map(|q| {
            let options = q
                .options
                .iter()
                .enumerate()
                .map(|(ix, opt)| {
                    let (clean_text, rec_in_label) = strip_recommended_marker(&opt.label);
                    let display = if clean_text.is_empty() {
                        opt.label.trim().to_string()
                    } else {
                        clean_text
                    };
                    ChoiceOption {
                        key: (ix + 1).to_string(),
                        text: display,
                        raw_label: Some(opt.label.clone()),
                        description: opt.description.clone(),
                        recommended: opt.recommended || rec_in_label,
                    }
                })
                .collect();
            ChoiceQuestion {
                id: (!q.id.is_empty()).then(|| q.id.clone()),
                header: q.header.clone(),
                prompt: q.prompt.clone(),
                options,
                multi_select: q.multi_select,
            }
        })
        .collect();
    ChoiceCardData {
        prefix_markdown: String::new(),
        suffix_markdown: String::new(),
        questions,
    }
}

/// Convert the user's [`ChoiceAnswer`]s on a native [`ChoiceCardData`] into the
/// `{ question_key -> Vec<String> }` map expected by `agl`'s `session.answer`.
pub fn question_answers_to_map(
    card: &ChoiceCardData,
    answers: &[ChoiceAnswer],
) -> Option<HashMap<String, Vec<String>>> {
    if card.questions.is_empty() || answers.len() < card.questions.len() {
        return None;
    }
    let mut out = HashMap::with_capacity(card.questions.len());
    for (q, ans) in card.questions.iter().zip(answers.iter()) {
        let mut vals: Vec<String> = ans
            .selected
            .iter()
            .filter_map(|&opt_ix| q.options.get(opt_ix))
            .map(|opt| opt.raw_label.clone().unwrap_or_else(|| opt.text.clone()))
            .collect();
        let custom = ans.custom.trim();
        if !custom.is_empty() {
            vals.push(custom.to_string());
        }
        if vals.is_empty() {
            return None;
        }
        let key = q.id.clone().unwrap_or_else(|| q.prompt.clone());
        out.insert(key, vals);
    }
    Some(out)
}

/// Reconstruct [`ChoiceAnswer`]s for a previously resolved native `ChatItem::Question`.
pub fn choice_answers_from_question_map(
    card: &ChoiceCardData,
    map: &HashMap<String, Vec<String>>,
) -> Vec<ChoiceAnswer> {
    card.questions
        .iter()
        .map(|q| {
            let key = q.id.as_deref().unwrap_or(q.prompt.as_str());
            let Some(vals) = map.get(key).or_else(|| map.get(q.prompt.as_str())) else {
                return ChoiceAnswer::default();
            };
            let mut selected = Vec::new();
            let mut custom_parts = Vec::new();
            for val in vals {
                let matched = q.options.iter().position(|opt| {
                    opt.raw_label.as_deref() == Some(val.as_str()) || opt.text == *val
                });
                if let Some(ix) = matched {
                    if !selected.contains(&ix) {
                        selected.push(ix);
                    }
                } else if !val.trim().is_empty() {
                    custom_parts.push(val.trim().to_string());
                }
            }
            ChoiceAnswer {
                selected,
                custom: custom_parts.join(", "),
            }
        })
        .collect()
}

/// Format the user's selections on a [`ChoiceCardData`] into a clear, readable
/// reply message that both humans and coding agents parse unambiguously.
pub fn format_choice_answer(card: &ChoiceCardData, answers: &[ChoiceAnswer]) -> Option<String> {
    if card.questions.is_empty() || answers.len() < card.questions.len() {
        return None;
    }
    let mut lines = Vec::with_capacity(card.questions.len());
    for (q_ix, (q, ans)) in card.questions.iter().zip(answers.iter()).enumerate() {
        let mut parts: Vec<String> = ans
            .selected
            .iter()
            .filter_map(|&opt_ix| q.options.get(opt_ix))
            .map(|opt| format!("[{}] {}", opt.key, opt.text))
            .collect();
        let custom = ans.custom.trim();
        if !custom.is_empty() {
            parts.push(custom.to_string());
        }
        if parts.is_empty() {
            return None;
        }
        let body = parts.join("；");
        if card.questions.len() == 1 {
            lines.push(body);
        } else {
            lines.push(format!("{}. {}", q_ix + 1, body));
        }
    }
    Some(lines.join("\n"))
}

fn find_option_by_token(q: &ChoiceQuestion, token: &str) -> Option<usize> {
    let cleaned = token
        .trim()
        .trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')' | '.' | '、' | ':' | '：' | ' '));
    if cleaned.is_empty() {
        return None;
    }
    q.options
        .iter()
        .position(|opt| opt.key.eq_ignore_ascii_case(cleaned))
}

/// Best-effort match of a subsequent user reply (such as `"3, 1"` or our
/// formatted `"1. [3] ...\n2. [1] ..."`) back to the selected options on a
/// historical [`ChoiceCardData`], so completed turns show what was chosen.
pub fn match_answered_choices(card: &ChoiceCardData, reply: &str) -> Option<Vec<ChoiceAnswer>> {
    let trimmed = reply.trim();
    if trimmed.is_empty() || card.questions.is_empty() {
        return None;
    }

    // 1. Multi-line formatted replies: `1. [3] ...` per question.
    if card.questions.len() > 1 {
        let non_empty: Vec<&str> = trimmed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if non_empty.len() == card.questions.len() {
            let mut matched = Vec::with_capacity(card.questions.len());
            let mut ok = true;
            for (q_ix, (q, line)) in card.questions.iter().zip(non_empty.iter()).enumerate() {
                let prefix_dot = format!("{}.", q_ix + 1);
                let prefix_paren = format!("{})", q_ix + 1);
                let rest = line
                    .strip_prefix(&prefix_dot)
                    .or_else(|| line.strip_prefix(&prefix_paren))
                    .unwrap_or(line)
                    .trim();
                let mut selected = Vec::new();
                for part in rest.split(['；', ';']) {
                    let part = part.trim();
                    if let Some(after) = part.strip_prefix('[')
                        && let Some(close) = after.find(']')
                        && let Some(opt_ix) = find_option_by_token(q, &after[..close])
                    {
                        if !selected.contains(&opt_ix) {
                            selected.push(opt_ix);
                        }
                    } else if let Some(opt_ix) = find_option_by_token(q, part) {
                        if !selected.contains(&opt_ix) {
                            selected.push(opt_ix);
                        }
                    }
                }
                if selected.is_empty() {
                    ok = false;
                    break;
                }
                matched.push(ChoiceAnswer {
                    selected,
                    custom: String::new(),
                });
            }
            if ok {
                return Some(matched);
            }
        }
    }

    // 2. Compact shorthand like `"3, 1"`, `"3，1"`, `"3 1"`, `"[3], [1]"`, or `"A, B"`.
    let tokens: Vec<&str> = trimmed
        .split(|c: char| matches!(c, ',' | '，' | '、' | ';' | '；' | '/' | '\n') || c.is_whitespace())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.len() == card.questions.len() {
        let mut matched = Vec::with_capacity(card.questions.len());
        let mut ok = true;
        for (q, tok) in card.questions.iter().zip(tokens.iter()) {
            if let Some(opt_ix) = find_option_by_token(q, tok) {
                matched.push(ChoiceAnswer {
                    selected: vec![opt_ix],
                    custom: String::new(),
                });
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            return Some(matched);
        }
    }

    // 3. Single-question reply like `"[3] ..."` or multi-select `"[1] ...；[3] ..."`.
    if card.questions.len() == 1 {
        let q = &card.questions[0];
        let mut selected = Vec::new();
        for part in trimmed.split(['；', ';', ',', '，']) {
            let part = part.trim();
            if let Some(after) = part.strip_prefix('[')
                && let Some(close) = after.find(']')
                && let Some(opt_ix) = find_option_by_token(q, &after[..close])
            {
                if !selected.contains(&opt_ix) {
                    selected.push(opt_ix);
                }
            } else if let Some(opt_ix) = find_option_by_token(q, part) {
                if !selected.contains(&opt_ix) {
                    selected.push(opt_ix);
                }
            }
        }
        if !selected.is_empty() {
            return Some(vec![ChoiceAnswer {
                selected,
                custom: String::new(),
            }]);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(title: &str, detail: Option<&str>, output: &str, ok: bool) -> ChatItem {
        ChatItem::Tool {
            id: "t1".into(),
            title: title.into(),
            detail: detail.map(str::to_string),
            path: None,
            output: Some(output.into()),
            status: if ok { ToolStatus::Done } else { ToolStatus::Failed },
            code: None,
            images: Vec::new(),
        }
    }

    #[test]
    fn headless_enabled_and_available_does_not_show_browser_setup_card() {
        let items = vec![tool(
            "Run",
            Some("/Applications/CodeAny.app/Contents/MacOS/codeany browser status --json"),
            &serde_json::json!({
                "enabled": false,
                "headless_enabled": true,
                "extension_connected": false,
                "default_mode": "headless",
                "headless_available": true,
                "is_server_mode": false
            })
            .to_string(),
            true,
        )];
        assert!(extract_automation_setup_cards(&items, &[0]).is_empty());
        assert!(!tool_requires_user_pause(
            "Run",
            Some("/Applications/CodeAny.app/Contents/MacOS/codeany browser status --json"),
            items[0].output_str(),
            true,
        ));
    }

    #[test]
    fn browser_disabled_when_both_extension_and_headless_off_triggers_card_and_pause() {
        let json = serde_json::json!({
            "enabled": false,
            "headless_enabled": false,
            "extension_connected": false,
            "default_mode": "not_installed",
            "headless_available": true,
            "is_server_mode": false
        })
        .to_string();
        let items = vec![tool("Browser", Some("status"), &json, true)];
        assert_eq!(
            extract_automation_setup_cards(&items, &[0]),
            vec![AutomationSetupCard::BrowserSetupRequired {
                extension_connected: false,
            }]
        );
        assert!(tool_requires_user_pause("Browser", Some("status"), &json, true));
    }

    #[test]
    fn headless_success_suppresses_browser_setup_card() {
        let items = vec![
            tool(
                "Run",
                Some("codeany browser open https://news.ycombinator.com --mode user"),
                "extension_not_connected: CodeAny Browser Extension is not connected",
                false,
            ),
            tool(
                "Run",
                Some("codeany browser open https://news.ycombinator.com --mode headless"),
                "# [1] Hacker News\nurl: https://news.ycombinator.com/  mode: headless\n\n[1] link",
                true,
            ),
        ];
        assert!(extract_automation_setup_cards(&items, &[0, 1]).is_empty());
    }

    #[test]
    fn grep_and_source_reads_do_not_trigger_cards_or_pauses() {
        let grep_cmd = Some("rg -n \"extension_not_connected\" crates/");
        let output = "crates/codeany-core/src/browser_use.rs:120: extension_not_connected: ...";
        assert!(!tool_requires_user_pause("Run", grep_cmd, output, true));
        let connect_json = serde_json::json!({
            "session_id": "sess_1",
            "connector": "gmail",
            "connect_url": "https://api.connany.com/connect/tok_1"
        })
        .to_string();
        assert!(!tool_requires_user_pause("Read", None, &connect_json, true));
        assert!(!tool_requires_user_pause(
            "Run",
            Some("rg -n \"connect_url\" crates/"),
            &connect_json,
            true
        ));
    }

    #[test]
    fn connector_connect_triggers_pause_for_mcp_and_cli() {
        let connect_json = serde_json::json!({
            "session_id": "sess_gmail_1",
            "connector": "gmail",
            "title": "Gmail",
            "connect_url": "https://api.connany.com/connect/tok_abc"
        })
        .to_string();
        assert!(tool_requires_user_pause("connect_connector", None, &connect_json, true));
        assert!(tool_requires_user_pause(
            "mcp__codeany_tasks__connect_connector",
            None,
            &connect_json,
            true
        ));
        assert!(tool_requires_user_pause(
            "Run",
            Some("'/Applications/CodeAny.app/Contents/MacOS/codeany' connectors connect gmail --json"),
            &connect_json,
            true
        ));
        assert!(tool_requires_user_pause(
            "Run",
            Some("CODEANY_HOME=/Users/idoubi/.codeany-dev '/Applications/CodeAny.app/Contents/MacOS/codeany' connectors connect gmail --json"),
            &connect_json,
            true
        ));
        assert!(tool_requires_user_pause(
            "Run",
            Some("zsh -lc 'codeany connectors connect gmail --json'"),
            &connect_json,
            true
        ));
    }

    #[test]
    fn extracts_multi_question_bracketed_choice_card_like_antigravity() {
        let text = "\
Grok Bot 在 Sumus 里希望放在哪个入口?
- [1] (Recommended) 在「新建智能体」的运行方式里新增第 3 种
- [2] 在「设置」侧边栏新增独立的「Grok Bot」集成页
- [3] 放在截图的「本地电脑 → 智能体」里
- [4] 放在截图的「本地电脑 → 联系人」里
Webhook 请求和回调的链路希望怎么走?
- [1] (Recommended) Sumus 服务端直接收发
- [2] 走本地电脑转发";

        let card = extract_choice_card_from_text(text).expect("should parse multi-question card");
        assert!(card.prefix_markdown.is_empty());
        assert!(card.suffix_markdown.is_empty());
        assert_eq!(card.questions.len(), 2);

        assert_eq!(card.questions[0].prompt, "Grok Bot 在 Sumus 里希望放在哪个入口?");
        assert_eq!(card.questions[0].options.len(), 4);
        assert!(card.questions[0].options[0].recommended);
        assert_eq!(card.questions[0].options[0].key, "1");
        assert_eq!(
            card.questions[0].options[0].text,
            "在「新建智能体」的运行方式里新增第 3 种"
        );
        assert!(!card.questions[0].options[2].recommended);

        assert_eq!(card.questions[1].prompt, "Webhook 请求和回调的链路希望怎么走?");
        assert_eq!(card.questions[1].options.len(), 2);
        assert!(card.questions[1].options[0].recommended);

        // Formatting and round-trip matching.
        let answers = vec![
            ChoiceAnswer { selected: vec![2], custom: String::new() },
            ChoiceAnswer { selected: vec![0], custom: String::new() },
        ];
        let formatted = format_choice_answer(&card, &answers).unwrap();
        assert_eq!(
            formatted,
            "1. [3] 放在截图的「本地电脑 → 智能体」里\n2. [1] Sumus 服务端直接收发"
        );
        assert_eq!(match_answered_choices(&card, &formatted), Some(answers.clone()));
        assert_eq!(match_answered_choices(&card, "3, 1"), Some(answers.clone()));
        assert_eq!(match_answered_choices(&card, "3，1"), Some(answers));
    }

    #[test]
    fn extracts_choice_card_with_prefix_suffix_and_multi_select() {
        let text = "\
开始前先确认一下需求：

你需要启用哪些组件？（可多选）
- [1] (推荐) 选择卡片
- [2] 密钥输入框
- [3] 横向滑动卡片

选完我立刻开始实现。";
        let card = extract_choice_card_from_text(text).expect("should parse");
        assert_eq!(card.prefix_markdown, "开始前先确认一下需求：");
        assert_eq!(card.suffix_markdown, "选完我立刻开始实现。");
        assert_eq!(card.questions.len(), 1);
        assert!(card.questions[0].multi_select);
        assert!(card.questions[0].options[0].recommended);
        assert_eq!(card.questions[0].options[0].text, "选择卡片");

        let ans = vec![ChoiceAnswer { selected: vec![0, 2], custom: "加个快捷键".into() }];
        let formatted = format_choice_answer(&card, &ans).unwrap();
        assert_eq!(formatted, "[1] 选择卡片；[3] 横向滑动卡片；加个快捷键");
    }

    #[test]
    fn ignores_regular_numbered_lists_and_code_blocks() {
        let summary = "\
我已经完成了以下改动：
1. 修复了渲染问题
2. 添加了单元测试
3. 更新了文档";
        assert!(extract_choice_card_from_text(summary).is_none());

        let plain_numbered_question = "\
你需要启用哪些组件？
1. (推荐) 选择卡片
2. 密钥输入框";
        assert!(extract_choice_card_from_text(plain_numbered_question).is_none());

        let fenced = "\
示例格式如下：
```markdown
你选哪一个？
- [1] 选项一
- [2] 选项二
```";
        assert!(extract_choice_card_from_text(fenced).is_none());

        let links = "\
参考链接：
- [1](https://example.com/1)
- [2](https://example.com/2)";
        assert!(extract_choice_card_from_text(links).is_none());

        let followup_questions = "\
你想把**这两件事**按什么顺序/方案推进?
1. **自动归档**(前面那版方案): 默认是 **7 天** 还是 **默认关闭**?
2. **缓存过期提示改造**: 直接**删掉大黄框,改成 T3 Code 风格的输入框 `Compact` 小芯片**(一期先做 `onReturn`, 或者顺带把后台 `beforeCacheExpires` 也做了)?";
        assert!(extract_choice_card_from_text(followup_questions).is_none());

        let clarification_questions = "\
开始前我想确认两个问题：
1. 数据库选 PostgreSQL 还是 SQLite？
2. 是否需要支持多租户？";
        assert!(extract_choice_card_from_text(clarification_questions).is_none());
    }

    #[test]
    fn native_question_items_round_trip_answers() {
        let items = vec![QuestionItem {
            id: "db".into(),
            header: Some("Database".into()),
            prompt: "Which database?".into(),
            options: vec![
                agl::protocol::QuestionOption {
                    label: "PostgreSQL (Recommended)".into(),
                    description: Some("Best for production".into()),
                    recommended: true,
                },
                agl::protocol::QuestionOption {
                    label: "SQLite".into(),
                    description: None,
                    recommended: false,
                },
            ],
            multi_select: false,
        }];
        let card = choice_card_from_questions(&items);
        assert_eq!(card.questions.len(), 1);
        assert_eq!(card.questions[0].header.as_deref(), Some("Database"));
        assert_eq!(card.questions[0].options[0].text, "PostgreSQL");
        assert_eq!(card.questions[0].options[0].raw_label.as_deref(), Some("PostgreSQL (Recommended)"));
        assert!(card.questions[0].options[0].recommended);

        let picked = vec![ChoiceAnswer { selected: vec![0], custom: String::new() }];
        let map = question_answers_to_map(&card, &picked).expect("map");
        assert_eq!(map.get("db").unwrap(), &vec!["PostgreSQL (Recommended)".to_string()]);
        assert_eq!(choice_answers_from_question_map(&card, &map), picked);
    }

    trait OutputHelper {
        fn output_str(&self) -> &str;
    }
    impl OutputHelper for ChatItem {
        fn output_str(&self) -> &str {
            match self {
                ChatItem::Tool { output: Some(o), .. } => o.as_str(),
                _ => "",
            }
        }
    }
}
