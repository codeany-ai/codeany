//! Shared detection for interactive inline turn cards (connector OAuth connect
//! cards and Browser / Computer Use setup cards).
//!
//! Used by both `hub` (to pause an active agent turn cleanly the moment a card
//! requires user action) and the desktop UI (to render those cards), so both
//! always agree on when user action is required.

use serde_json::Value;

use crate::threads::{ChatItem, ToolStatus};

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
