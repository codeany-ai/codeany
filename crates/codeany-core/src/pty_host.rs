//! This device's shells, for the terminal panel of another device whose
//! window shows a workspace here.
//!
//! A local WebSocket server, reached like the agl daemon and the thread
//! service: through a paired device's encrypted link or the relay, and only
//! while this device shares its agents. One connection is one shell:
//!
//! ```text
//!   → {"open":{"cwd":"/path","cols":80,"rows":24}}     (text, first)
//!   ← {"ok":true} | {"error":"…"}
//!   → keys (binary) · {"resize":{"cols":…,"rows":…}}  (text)
//!   ← output (binary) · {"exit":true} when the shell ends
//! ```
//!
//! Closing the connection ends the shell.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock};

use anyhow::{Context as _, Result};
use futures::{SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

/// Maximum raw PTY scrollback kept per persistent mux session for instant replay.
const MUX_SCROLLBACK_BYTES: usize = 256 * 1024;

/// Structured metadata for a persistent multiplexer pane session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxMeta {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// One of `"working"`, `"waiting"`, `"done"`, `"error"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_kind: Option<String>,
    #[serde(default)]
    pub exited: bool,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub last_output_at: u64,
}

/// Detect a known coding agent from a terminal title, command line, or banner text.
pub fn detect_agent_from_text(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();
    let checks: &[(&str, &[&str])] = &[
        ("claude", &["claude code", "claude-code", "claude"]),
        ("codex", &["openai codex", "codex"]),
        ("antigravity", &["antigravity", "agy"]),
        ("gemini", &["gemini cli", "gemini"]),
        ("cursor", &["cursor-agent", "cursor"]),
        ("opencode", &["opencode"]),
        ("hermes", &["hermes"]),
        ("kimi", &["kimi"]),
        ("grok", &["grok"]),
        ("droid", &["droid"]),
        ("kilocode", &["kilocode"]),
        ("openclaw", &["openclaw"]),
    ];
    for (agent, needles) in checks {
        for needle in *needles {
            if contains_word(&lower, needle) {
                return Some(*agent);
            }
        }
    }
    None
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let end = abs + needle.len();
        let before_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// Tracks DEC private terminal modes (alt screen, mouse reporting, SGR/UTF-8
/// mouse encoding, alternate scroll, application cursor, bracketed paste) from
/// scrollback bytes evicted out of the bounded mux replay ring buffer, so a
/// reattaching client still restores active TUI modes.
#[derive(Clone, Debug)]
struct EvictedDecModes {
    state: DecModeScanState,
    current_param: Option<u16>,
    params: Vec<u16>,
    app_cursor: bool,
    alt_screen: bool,
    mouse_mode: EvictedMouseMode,
    mouse_encoding: EvictedMouseEncoding,
    alternate_scroll: bool,
    bracketed_paste: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecModeScanState {
    Ground,
    Esc,
    CsiStart,
    CsiPrivate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EvictedMouseMode {
    None,
    Click,
    Drag,
    Motion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EvictedMouseEncoding {
    Normal,
    Utf8,
    Sgr,
}

impl Default for EvictedDecModes {
    fn default() -> Self {
        Self {
            state: DecModeScanState::Ground,
            current_param: None,
            params: Vec::new(),
            app_cursor: false,
            alt_screen: false,
            mouse_mode: EvictedMouseMode::None,
            mouse_encoding: EvictedMouseEncoding::Normal,
            alternate_scroll: true,
            bracketed_paste: false,
        }
    }
}

impl EvictedDecModes {
    fn reset_modes(&mut self) {
        self.app_cursor = false;
        self.alt_screen = false;
        self.mouse_mode = EvictedMouseMode::None;
        self.mouse_encoding = EvictedMouseEncoding::Normal;
        self.alternate_scroll = true;
        self.bracketed_paste = false;
    }

    fn advance_slice(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.advance(b);
        }
    }

    fn advance(&mut self, byte: u8) {
        match self.state {
            DecModeScanState::Ground => {
                if byte == 0x1b {
                    self.state = DecModeScanState::Esc;
                }
            }
            DecModeScanState::Esc => match byte {
                b'[' => self.state = DecModeScanState::CsiStart,
                b'c' => {
                    self.reset_modes();
                    self.state = DecModeScanState::Ground;
                }
                0x1b => {}
                _ => self.state = DecModeScanState::Ground,
            },
            DecModeScanState::CsiStart => match byte {
                b'?' => {
                    self.params.clear();
                    self.current_param = None;
                    self.state = DecModeScanState::CsiPrivate;
                }
                0x1b => self.state = DecModeScanState::Esc,
                _ => self.state = DecModeScanState::Ground,
            },
            DecModeScanState::CsiPrivate => match byte {
                b'0'..=b'9' => {
                    let digit = (byte - b'0') as u16;
                    self.current_param = Some(
                        self.current_param
                            .unwrap_or(0)
                            .saturating_mul(10)
                            .saturating_add(digit),
                    );
                }
                b';' => {
                    if self.params.len() < 16 {
                        self.params.push(self.current_param.take().unwrap_or(0));
                    } else {
                        self.current_param = None;
                    }
                }
                b'h' | b'l' => {
                    if let Some(p) = self.current_param.take() {
                        if self.params.len() < 16 {
                            self.params.push(p);
                        }
                    }
                    let enable = byte == b'h';
                    let count = self.params.len();
                    for i in 0..count {
                        let param = self.params[i];
                        self.apply_mode(param, enable);
                    }
                    self.params.clear();
                    self.state = DecModeScanState::Ground;
                }
                0x1b => {
                    self.params.clear();
                    self.current_param = None;
                    self.state = DecModeScanState::Esc;
                }
                _ => {
                    self.params.clear();
                    self.current_param = None;
                    self.state = DecModeScanState::Ground;
                }
            },
        }
    }

    fn apply_mode(&mut self, param: u16, enable: bool) {
        match param {
            1 => self.app_cursor = enable,
            47 | 1047 | 1049 => self.alt_screen = enable,
            1000 => {
                self.mouse_mode = if enable {
                    EvictedMouseMode::Click
                } else {
                    EvictedMouseMode::None
                };
            }
            1002 => {
                self.mouse_mode = if enable {
                    EvictedMouseMode::Drag
                } else {
                    EvictedMouseMode::None
                };
            }
            1003 => {
                self.mouse_mode = if enable {
                    EvictedMouseMode::Motion
                } else {
                    EvictedMouseMode::None
                };
            }
            1005 => {
                if enable {
                    self.mouse_encoding = EvictedMouseEncoding::Utf8;
                } else if self.mouse_encoding == EvictedMouseEncoding::Utf8 {
                    self.mouse_encoding = EvictedMouseEncoding::Normal;
                }
            }
            1006 => {
                if enable {
                    self.mouse_encoding = EvictedMouseEncoding::Sgr;
                } else if self.mouse_encoding == EvictedMouseEncoding::Sgr {
                    self.mouse_encoding = EvictedMouseEncoding::Normal;
                }
            }
            1007 => self.alternate_scroll = enable,
            2004 => self.bracketed_paste = enable,
            _ => {}
        }
    }

    fn prefix_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.alt_screen {
            out.extend_from_slice(b"\x1b[?1049h");
        }
        if self.app_cursor {
            out.extend_from_slice(b"\x1b[?1h");
        }
        match self.mouse_mode {
            EvictedMouseMode::None => {}
            EvictedMouseMode::Click => out.extend_from_slice(b"\x1b[?1000h"),
            EvictedMouseMode::Drag => out.extend_from_slice(b"\x1b[?1002h"),
            EvictedMouseMode::Motion => out.extend_from_slice(b"\x1b[?1003h"),
        }
        match self.mouse_encoding {
            EvictedMouseEncoding::Normal => {}
            EvictedMouseEncoding::Utf8 => out.extend_from_slice(b"\x1b[?1005h"),
            EvictedMouseEncoding::Sgr => out.extend_from_slice(b"\x1b[?1006h"),
        }
        if !self.alternate_scroll {
            out.extend_from_slice(b"\x1b[?1007l");
        }
        if self.bracketed_paste {
            out.extend_from_slice(b"\x1b[?2004h");
        }
        out
    }
}

fn push_mux_scrollback(
    scrollback: &mut VecDeque<u8>,
    evicted_modes: &mut EvictedDecModes,
    chunk: &[u8],
    limit: usize,
) -> usize {
    if chunk.len() >= limit {
        let prev_len = scrollback.len();
        for b in scrollback.drain(..) {
            evicted_modes.advance(b);
        }
        let split = chunk.len() - limit;
        evicted_modes.advance_slice(&chunk[..split]);
        scrollback.extend(&chunk[split..]);
        return prev_len.saturating_add(split);
    }
    let overflow = scrollback
        .len()
        .saturating_add(chunk.len())
        .saturating_sub(limit);
    let mut evicted = 0;
    if overflow > 0 {
        let drain = overflow.min(scrollback.len());
        for b in scrollback.drain(..drain) {
            evicted_modes.advance(b);
        }
        evicted = drain;
    }
    scrollback.extend(chunk);
    evicted
}

#[cfg(any(unix, windows, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct ReplaySnapshot {
    bytes: Vec<u8>,
    initial_size: (u16, u16),
    current_size: (u16, u16),
    /// Byte offsets into `bytes` where the PTY dimensions changed to `(cols, rows)`.
    resizes: Vec<(usize, u16, u16)>,
}

/// Bounded raw PTY scrollback ring buffer that preserves:
/// 1. DEC private modes evicted from the front (`EvictedDecModes`), and
/// 2. The PTY `(cols, rows)` timeline (`start_size` at the start of the
///    retained buffer plus `(byte_offset, cols, rows)` resize checkpoints),
/// so reattaching clients replay historical bytes at the exact dimensions they
/// were produced under before resizing to the live pane size.
#[cfg(any(unix, windows, test))]
struct MuxScrollback {
    bytes: VecDeque<u8>,
    evicted_modes: EvictedDecModes,
    start_offset: u64,
    start_size: (u16, u16),
    current_size: (u16, u16),
    resizes: VecDeque<(u64, u16, u16)>,
}

#[cfg(any(unix, windows, test))]
impl MuxScrollback {
    fn new(initial_size: (u16, u16)) -> Self {
        Self {
            bytes: VecDeque::with_capacity(64 * 1024),
            evicted_modes: EvictedDecModes::default(),
            start_offset: 0,
            start_size: initial_size,
            current_size: initial_size,
            resizes: VecDeque::new(),
        }
    }

    fn end_offset(&self) -> u64 {
        self.start_offset.saturating_add(self.bytes.len() as u64)
    }

    fn push(&mut self, chunk: &[u8], limit: usize) {
        let evicted = push_mux_scrollback(&mut self.bytes, &mut self.evicted_modes, chunk, limit);
        if evicted > 0 {
            self.start_offset = self.start_offset.saturating_add(evicted as u64);
            while let Some(&(off, cols, rows)) = self.resizes.front() {
                if off <= self.start_offset {
                    self.start_size = (cols, rows);
                    self.resizes.pop_front();
                } else {
                    break;
                }
            }
        }
    }

    fn record_resize(&mut self, size: (u16, u16)) {
        if self.current_size == size {
            return;
        }
        self.current_size = size;
        let offset = self.end_offset();
        if offset == self.start_offset {
            self.start_size = size;
            self.resizes.clear();
            return;
        }
        if let Some(last) = self.resizes.back_mut() {
            if last.0 == offset {
                last.1 = size.0;
                last.2 = size.1;
                return;
            }
        }
        self.resizes.push_back((offset, size.0, size.1));
    }

    fn tail_bytes(&self, max_len: usize) -> Vec<u8> {
        let take = self.bytes.len().min(max_len);
        self.bytes
            .iter()
            .skip(self.bytes.len() - take)
            .copied()
            .collect()
    }

    fn snapshot(&self) -> ReplaySnapshot {
        let prefix = self.evicted_modes.prefix_bytes();
        let prefix_len = prefix.len();
        let mut bytes = prefix;
        bytes.reserve(self.bytes.len());
        bytes.extend(self.bytes.iter().copied());
        let resizes = self
            .resizes
            .iter()
            .filter_map(|&(off, cols, rows)| {
                let rel = usize::try_from(off.checked_sub(self.start_offset)?).ok()?;
                let pos = prefix_len.checked_add(rel)?;
                (pos <= bytes.len()).then_some((pos, cols, rows))
            })
            .collect();
        ReplaySnapshot {
            bytes,
            initial_size: self.start_size,
            current_size: self.current_size,
            resizes,
        }
    }
}

/// Strip ANSI CSI/OSC escape sequences and carriage-return overwrites to yield
/// clean readable text for `codeany term read`.
pub fn strip_ansi(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    // CSI: read until final byte 0x40..=0x7E
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    // OSC: terminated by BEL (\x07) or ST (\x1b\\)
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some('(' | ')' | '*' | '+') => {
                    chars.next();
                    chars.next();
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                continue;
            }
            // Carriage return without newline overwrites the current line.
            if let Some(nl) = out.rfind('\n') {
                out.truncate(nl + 1);
            } else {
                out.clear();
            }
            continue;
        }
        if ch == '\x08' {
            out.pop();
            continue;
        }
        if ch == '\n' || ch == '\t' || (!ch.is_control()) {
            out.push(ch);
        }
    }
    out
}

/// Extract the last OSC 0/2 window title from a raw PTY chunk, if any.
fn extract_osc_title(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut last = None;
    let mut rest = text;
    while let Some(idx) = rest.find("\x1b]") {
        rest = &rest[idx + 2..];
        let after_code = rest
            .strip_prefix("0;")
            .or_else(|| rest.strip_prefix("2;"));
        let Some(body) = after_code else {
            continue;
        };
        let end = body
            .find('\x07')
            .into_iter()
            .chain(body.find("\x1b\\"))
            .min();
        if let Some(end) = end {
            let title = body[..end].trim();
            if !title.is_empty() {
                last = Some(title.to_string());
            }
            rest = &body[end..];
        } else {
            break;
        }
    }
    last
}

/// Percent-decode a file URI path (e.g. `my%20dir` → `my dir`).
fn percent_decode_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extract the last OSC 7 (`\x1b]7;file://host/path\x07`) or Windows Terminal /
/// ConEmu OSC 9;9 (`\x1b]9;9;C:\path\x07`) working directory from a raw PTY chunk.
fn extract_osc_cwd(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut last = None;
    let mut rest = text.as_ref();
    while let Some(idx) = rest.find("\x1b]") {
        rest = &rest[idx + 2..];
        let end = rest
            .find('\x07')
            .into_iter()
            .chain(rest.find("\x1b\\"))
            .min();
        let Some(end) = end else { break };
        let payload = &rest[..end];
        rest = &rest[end..];

        if let Some(body) = payload.strip_prefix("7;") {
            let uri = body.trim();
            let raw_path = if let Some(after_scheme) = uri.strip_prefix("file://") {
                after_scheme.find('/').map(|slash| &after_scheme[slash..])
            } else if uri.starts_with('/') {
                Some(uri)
            } else {
                None
            };
            if let Some(raw_path) = raw_path {
                let decoded = percent_decode_path(raw_path);
                let decoded = if decoded.len() >= 3
                    && decoded.as_bytes()[0] == b'/'
                    && decoded.as_bytes()[1].is_ascii_alphabetic()
                    && decoded.as_bytes()[2] == b':'
                {
                    decoded[1..].to_string()
                } else {
                    decoded
                };
                let normalized = if decoded.len() > 3 && decoded.as_bytes()[1] == b':' {
                    decoded.trim_end_matches(['/', '\\']).to_string()
                } else if decoded.len() > 1 && decoded.starts_with('/') {
                    decoded.trim_end_matches('/').to_string()
                } else {
                    decoded
                };
                if normalized.starts_with('/')
                    || (normalized.len() >= 2
                        && normalized.as_bytes()[0].is_ascii_alphabetic()
                        && normalized.as_bytes()[1] == b':')
                {
                    last = Some(normalized);
                }
            }
        } else if let Some(body) = payload.strip_prefix("9;9;") {
            let dir = body.trim().trim_matches('"').trim();
            if !dir.is_empty() {
                let normalized = if dir.len() > 3 && dir.as_bytes()[1] == b':' {
                    dir.trim_end_matches(['/', '\\']).to_string()
                } else {
                    dir.to_string()
                };
                last = Some(normalized);
            }
        }
    }
    last
}

/// Extract the last OSC 9 / OSC 777 / OSC 99 desktop notification body from a raw PTY chunk.
fn extract_osc_notification(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut last = None;
    let mut rest = text;
    while let Some(idx) = rest.find("\x1b]") {
        rest = &rest[idx + 2..];
        let end = rest
            .find('\x07')
            .into_iter()
            .chain(rest.find("\x1b\\"))
            .min();
        let Some(end) = end else { break };
        let payload = &rest[..end];
        rest = &rest[end..];

        if let Some(body) = payload.strip_prefix("9;") {
            // Skip ConEmu progress sequences `9;4;<state>;<pct>` and CWD `9;9;<dir>`.
            if !body.starts_with("4;") && !body.starts_with("9;") {
                let msg = body.trim();
                if !msg.is_empty() {
                    last = Some(msg.to_string());
                }
            }
        } else if let Some(body) = payload.strip_prefix("777;notify;") {
            let mut parts = body.splitn(2, ';');
            let title = parts.next().unwrap_or("").trim();
            let msg = parts.next().unwrap_or("").trim();
            let chosen = if !msg.is_empty() { msg } else { title };
            if !chosen.is_empty() {
                last = Some(chosen.to_string());
            }
        } else if let Some(body) = payload.strip_prefix("99;") {
            if let Some((_, msg)) = body.split_once(';') {
                let msg = msg.trim();
                if !msg.is_empty() {
                    last = Some(msg.to_string());
                }
            }
        }
    }
    last
}

fn classify_osc_notification(msg: &str) -> (&'static str, String) {
    let lower = msg.to_lowercase();
    let short: String = msg.chars().take(36).collect();
    if [
        "permission",
        "approve",
        "approval",
        "confirm",
        "allow",
        "waiting",
        "input",
        "question",
        "needs your",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        ("waiting", short)
    } else {
        ("done", short)
    }
}

fn looks_like_working_chunk(clean: &str) -> bool {
    const SPINNERS: &[char] = &[
        '⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏', '◐', '◓', '◑', '◒', '⣾', '⣽', '⣻',
        '⢿', '⡿', '⣟', '⣯', '⣷',
    ];
    if clean.chars().any(|c| SPINNERS.contains(&c)) {
        return true;
    }
    let lower = clean.to_lowercase();
    [
        "esc to interrupt",
        "ctrl+c to interrupt",
        "thinking…",
        "thinking...",
        "working…",
        "working...",
        "sautéing",
        "searching…",
        "running tool",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn looks_like_approval_prompt(recent_clean: &str) -> bool {
    let tail: String = recent_clean
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(12)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    [
        "do you want to proceed",
        "do you want to allow",
        "do you want to run",
        "allow once",
        "always allow",
        "yes, allow",
        "permission required",
        "needs your approval",
        "waiting for approval",
        "waiting for confirmation",
        "press enter to continue",
        "[y/n]",
        "[y/n]:",
        "(y/n)",
    ]
    .iter()
    .any(|kw| tail.contains(kw))
}

fn looks_like_done_cue(recent_clean: &str) -> bool {
    let tail: String = recent_clean
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(8)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    [
        "worked for ",
        "sautéed for ",
        "baked for ",
        "cooked for ",
        "brewed for ",
        "task completed",
    ]
    .iter()
    .any(|kw| tail.contains(kw))
}

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The service another device asks for.
pub const SERVICE: &str = "codeany.pty";

/// Wire protocol version for the standalone persistent `codeany pty-daemon`.
/// Keeping this independent of the CodeAny desktop/core release version lets
/// running terminals survive desktop restarts, upgrades, and `codeany serve` restarts.
pub const DAEMON_PROTOCOL: u64 = 1;

static URL: tokio::sync::Mutex<Option<String>> = tokio::sync::Mutex::const_new(None);
static DAEMON_START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static IS_DAEMON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub protocol: u64,
    #[serde(default)]
    pub version: String,
}

pub fn daemon_file() -> std::path::PathBuf {
    crate::paths::home().join("pty-daemon.json")
}

fn daemon_lock_file() -> std::path::PathBuf {
    crate::paths::home().join("pty-daemon.lock")
}

fn daemon_log_file() -> std::path::PathBuf {
    crate::paths::home().join("pty-daemon.log")
}

pub fn read_daemon_info() -> Option<DaemonInfo> {
    let bytes = std::fs::read(daemon_file()).ok()?;
    let info: DaemonInfo = serde_json::from_slice(&bytes).ok()?;
    if info.protocol != DAEMON_PROTOCOL || info.port == 0 || info.token.is_empty() {
        return None;
    }
    if !crate::device_cli::pid_alive(info.pid) {
        return None;
    }
    Some(info)
}

fn remove_daemon_file_if_pid(pid: u32) {
    let path = daemon_file();
    let ours = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<DaemonInfo>(&bytes).ok())
        .is_some_and(|info| info.pid == pid);
    if ours {
        let _ = std::fs::remove_file(path);
    }
}

async fn probe_daemon_url(info: &DaemonInfo) -> Option<String> {
    let addr = ("127.0.0.1", info.port);
    tokio::time::timeout(std::time::Duration::from_millis(300), TcpStream::connect(addr))
        .await
        .ok()?
        .ok()?;
    Some(format!("ws://127.0.0.1:{}/pty?token={}", info.port, info.token))
}

fn use_standalone_daemon() -> bool {
    cfg!(unix)
        && !cfg!(test)
        && !IS_DAEMON.load(std::sync::atomic::Ordering::Acquire)
        && std::env::var_os("CODEANY_EMBEDDED_PTY").is_none()
}

/// Returns the URL of an already-running local PTY daemon (or embedded listener)
/// without spawning a new daemon if none is active yet.
pub async fn existing_daemon_url() -> Option<String> {
    if use_standalone_daemon() {
        if let Some(info) = read_daemon_info() {
            if let Some(url) = probe_daemon_url(&info).await {
                return Some(url);
            }
        }
    }
    URL.lock().await.clone()
}

/// The local URL of the shell service, started on first use.
///
/// On Unix desktop/server builds this connects to (or spawns) the standalone
/// persistent `codeany pty-daemon` so running terminal panes survive desktop
/// restarts, upgrades, and `codeany serve` restarts.
pub async fn server_url() -> Result<String> {
    if use_standalone_daemon() {
        let _guard = DAEMON_START.lock().await;
        if let Some(info) = read_daemon_info() {
            if let Some(url) = probe_daemon_url(&info).await {
                return Ok(url);
            }
        }
        match ensure_standalone_daemon().await {
            Ok(url) => return Ok(url),
            Err(err) => {
                eprintln!(
                    "codeany: could not start standalone pty-daemon ({err:#}); falling back to in-process pty"
                );
            }
        }
    }
    embedded_server_url().await
}

#[cfg(unix)]
async fn ensure_standalone_daemon() -> Result<String> {
    use std::process::Stdio;
    let home = crate::paths::home();
    let _ = std::fs::create_dir_all(&home);
    let log = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(daemon_log_file())
        .context("open pty-daemon.log")?;
    let exe = std::env::current_exe().context("resolve current executable")?;
    let mut cmd = crate::command(exe);
    cmd.arg("pty-daemon");
    cmd.env("CODEANY_HOME", &home);
    // Restore the user's real agent env vars (CODEX_HOME, CLAUDE_CONFIG_DIR, …)
    // in case `codeany serve` is the process spawning `pty-daemon`.
    crate::agl_bridge::restore_agent_env(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    let mut child = cmd.spawn().context("spawn codeany pty-daemon")?;
    // Reap in background if it exits before us; if we exit first, init/launchd adopts it.
    std::thread::spawn(move || {
        let _ = child.wait();
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Some(info) = read_daemon_info() {
            if let Some(url) = probe_daemon_url(&info).await {
                return Ok(url);
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }
    anyhow::bail!(
        "timed out waiting for pty-daemon (see {})",
        daemon_log_file().display()
    )
}

#[cfg(not(unix))]
async fn ensure_standalone_daemon() -> Result<String> {
    anyhow::bail!("standalone pty-daemon is only supported on Unix")
}

/// Start (or reuse) an in-process PTY WebSocket listener.
async fn embedded_server_url() -> Result<String> {
    let mut started = URL.lock().await;
    if let Some(url) = started.clone() {
        return Ok(url);
    }
    // The cached listener must outlive whichever caller first opens it.
    let runtime = crate::agl_bridge::runtime();
    let listener = runtime.spawn(TcpListener::bind(("127.0.0.1", 0))).await??;
    let port = listener.local_addr()?.port();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let url = format!("ws://127.0.0.1:{port}/pty?token={token}");
    runtime.spawn(async move {
        serve_listener(listener, token).await;
    });
    *started = Some(url.clone());
    Ok(url)
}

async fn serve_listener(listener: TcpListener, token: String) {
    loop {
        let (socket, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                eprintln!("codeany: pty listener accept error: {err}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let token = token.clone();
        tokio::spawn(async move {
            use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
            let check = |req: &Request, resp: Response| {
                let ok = req.uri().query().is_some_and(|q| q.split('&').any(|kv| kv == format!("token={token}")));
                if ok {
                    Ok(resp)
                } else {
                    let mut refused = ErrorResponse::new(None);
                    *refused.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                    Err(refused)
                }
            };
            if let Ok(ws) = tokio_tungstenite::accept_hdr_async(socket, check).await {
                serve(ws).await;
            }
        });
    }
}

/// Run the standalone persistent terminal multiplexer daemon (`codeany pty-daemon`).
/// Survives desktop restarts, upgrades, and `codeany serve` restarts.
#[cfg(unix)]
pub fn run_daemon() -> i32 {
    IS_DAEMON.store(true, std::sync::atomic::Ordering::Release);
    crate::serve::raise_nofile_limit();

    let lock_path = daemon_lock_file();
    if let Some(dir) = lock_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let lock_file = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
    {
        Ok(f) => f,
        Err(err) => {
            eprintln!("codeany pty-daemon: cannot open {}: {err}", lock_path.display());
            return 1;
        }
    };
    let mut locked = false;
    for attempt in 0..10 {
        match lock_file.try_lock() {
            Ok(()) => {
                locked = true;
                break;
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                if read_daemon_info().is_some() {
                    return 0;
                }
                if attempt < 9 {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
            Err(std::fs::TryLockError::Error(err)) => {
                eprintln!("codeany pty-daemon: lock error: {err}");
                return 1;
            }
        }
    }
    if !locked {
        return if read_daemon_info().is_some() { 0 } else { 1 };
    }

    struct DaemonFileGuard(u32);
    impl Drop for DaemonFileGuard {
        fn drop(&mut self) {
            remove_daemon_file_if_pid(self.0);
        }
    }

    let pid = std::process::id();
    let code = crate::agl_bridge::runtime().block_on(async move {
        let listener = match TcpListener::bind(("127.0.0.1", 0)).await {
            Ok(l) => l,
            Err(err) => {
                eprintln!("codeany pty-daemon: bind failed: {err}");
                return 1;
            }
        };
        let port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(err) => {
                eprintln!("codeany pty-daemon: local_addr failed: {err}");
                return 1;
            }
        };
        let token = uuid::Uuid::new_v4().simple().to_string();
        let info = DaemonInfo {
            pid,
            port,
            token: token.clone(),
            protocol: DAEMON_PROTOCOL,
            version: env!("CARGO_PKG_VERSION").to_string(),
        };
        if let Err(err) = agl::config::write_private(
            &daemon_file(),
            &serde_json::to_vec(&info).unwrap_or_default(),
        ) {
            eprintln!("codeany pty-daemon: write daemon file failed: {err:#}");
            return 1;
        }
        let _guard = DaemonFileGuard(pid);
        let url = format!("ws://127.0.0.1:{port}/pty?token={token}");
        *URL.lock().await = Some(url);

        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut sig) => {
                    sig.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = serve_listener(listener, token) => 0,
            _ = terminate => 0,
            _ = async {
                if tokio::signal::ctrl_c().await.is_err() {
                    std::future::pending::<()>().await;
                }
            } => 0,
        }
    });
    drop(lock_file);
    code
}

#[cfg(not(unix))]
pub fn run_daemon() -> i32 {
    eprintln!("codeany: standalone pty-daemon is only supported on Unix");
    1
}

/// Explicitly stop the standalone persistent PTY daemon (terminating its live shells).
#[cfg(unix)]
pub fn stop_daemon() -> Result<bool> {
    let Some(info) = read_daemon_info() else {
        let _ = std::fs::remove_file(daemon_file());
        return Ok(false);
    };
    let pid = info.pid;
    // SAFETY: `pid` came from our private `pty-daemon.json` and passed `pid_alive`.
    unsafe {
        let _ = libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if !crate::device_cli::pid_alive(pid) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    remove_daemon_file_if_pid(pid);
    Ok(true)
}

#[cfg(not(unix))]
pub fn stop_daemon() -> Result<bool> {
    Ok(false)
}

/// Maximum time a single WebSocket write may block before treating the client as stalled.
const WS_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const WS_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

async fn ws_send<S>(sink: &mut S, msg: Message) -> bool
where
    S: futures::Sink<Message> + Unpin,
{
    matches!(
        tokio::time::timeout(WS_WRITE_TIMEOUT, sink.send(msg)).await,
        Ok(Ok(()))
    )
}

async fn ws_close<S>(sink: &mut S)
where
    S: futures::Sink<Message> + Unpin,
{
    let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, sink.close()).await;
}

/// Proxy an incoming `/pty` WebSocket (e.g. from `sync`'s SSH/remote route) to
/// the standalone `pty-daemon`, or serve it directly when running in-process.
pub async fn proxy_or_serve(ws: WebSocketStream<TcpStream>) {
    if !use_standalone_daemon() {
        serve(ws).await;
        return;
    }
    let Ok(url) = server_url().await else {
        serve(ws).await;
        return;
    };
    let Ok((upstream, _)) = tokio_tungstenite::connect_async(url.as_str()).await else {
        serve(ws).await;
        return;
    };
    let (mut client_tx, mut client_rx) = ws.split();
    let (mut up_tx, mut up_rx) = upstream.split();
    loop {
        tokio::select! {
            msg = client_rx.next() => match msg {
                Some(Ok(m)) => {
                    if !ws_send(&mut up_tx, m).await {
                        break;
                    }
                }
                _ => break,
            },
            msg = up_rx.next() => match msg {
                Some(Ok(m)) => {
                    if !ws_send(&mut client_tx, m).await {
                        break;
                    }
                }
                _ => break,
            },
        }
    }
    ws_close(&mut client_tx).await;
    ws_close(&mut up_tx).await;
}

/// Single JSON request/response against a running PTY WebSocket server.
pub async fn rpc_call(url: &str, payload: Value) -> Result<Value> {
    let (mut ws, _) = tokio_tungstenite::connect_async(url)
        .await
        .context("connect to pty-daemon")?;
    ws.send(Message::Text(payload.to_string().into()))
        .await
        .context("send pty-daemon request")?;
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
        .await
        .context("pty-daemon request timed out")?
        .context("pty-daemon closed connection")??;
    let _ = ws.close(None).await;
    let text = match reply {
        Message::Text(t) => t.to_string(),
        other => anyhow::bail!("unexpected pty-daemon reply: {other:?}"),
    };
    let value: Value = serde_json::from_str(&text).context("parse pty-daemon reply")?;
    if let Some(err) = value["error"].as_str() {
        anyhow::bail!("{err}");
    }
    Ok(value)
}

pub(crate) async fn serve(mut ws: WebSocketStream<TcpStream>) {
    // The first message selects either an ephemeral shell (`open`) or a
    // persistent multiplexer command (`attach`, `list`, `send`, `read`, `kill`, `set_status`, `ping`).
    let first = tokio::time::timeout(std::time::Duration::from_secs(10), ws.next()).await;
    let Ok(Some(Ok(Message::Text(text)))) = first else { return };
    let request: Value = serde_json::from_str(&text).unwrap_or_default();

    if request.get("ping").is_some_and(|v| v.as_bool() == Some(true) || v.is_object()) {
        let _ = ws
            .send(Message::Text(
                json!({
                    "ok": true,
                    "pid": std::process::id(),
                    "protocol": DAEMON_PROTOCOL,
                    "version": env!("CARGO_PKG_VERSION"),
                })
                .to_string()
                .into(),
            ))
            .await;
        return;
    }

    if request["open"].is_object() {
        let open = &request["open"];
        let cwd = match resolve_cwd(open) {
            Ok(cwd) => cwd,
            Err(error) => {
                let _ = ws.send(Message::Text(json!({ "error": format!("{error:#}") }).to_string().into())).await;
                return;
            }
        };
        let size = (cells(&open["cols"], 80), cells(&open["rows"], 24));
        let command = open["command"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        shell::run(ws, cwd, size, command).await;
        return;
    }

    if request["attach"].is_object() {
        shell::attach(ws, &request["attach"]).await;
        return;
    }

    if request["list"].is_object() || request.get("list").is_some_and(Value::is_boolean) {
        let sessions = shell::list_sessions();
        let _ = ws.send(Message::Text(json!({ "ok": true, "sessions": sessions }).to_string().into())).await;
        return;
    }

    if request["kill"].is_object() {
        let id = request["kill"]["id"].as_str().unwrap_or("");
        let killed = shell::kill_session(id);
        let _ = ws.send(Message::Text(json!({ "ok": true, "killed": killed }).to_string().into())).await;
        return;
    }

    if request["send"].is_object() {
        let p = &request["send"];
        let id = p["id"].as_str().unwrap_or("");
        let text = p["text"].as_str().unwrap_or("");
        let enter = p["enter"].as_bool().unwrap_or(true);
        let resp = match shell::send_to_session(id, text, enter) {
            Ok(()) => json!({ "ok": true }),
            Err(err) => json!({ "error": format!("{err:#}") }),
        };
        let _ = ws.send(Message::Text(resp.to_string().into())).await;
        return;
    }

    if request["read"].is_object() {
        let p = &request["read"];
        let id = p["id"].as_str().unwrap_or("");
        let lines = p["lines"].as_u64().unwrap_or(80).clamp(1, 2000) as usize;
        let raw = p["raw"].as_bool().unwrap_or(false);
        let resp = match shell::read_session(id, lines, raw) {
            Ok((text, meta)) => json!({ "ok": true, "text": text, "meta": meta }),
            Err(err) => json!({ "error": format!("{err:#}") }),
        };
        let _ = ws.send(Message::Text(resp.to_string().into())).await;
        return;
    }

    if request["set_status"].is_object() {
        let p = &request["set_status"];
        let resp = match shell::set_session_status(p) {
            Ok(meta) => json!({ "ok": true, "meta": meta }),
            Err(err) => json!({ "error": format!("{err:#}") }),
        };
        let _ = ws.send(Message::Text(resp.to_string().into())).await;
        return;
    }

    let _ = ws.send(Message::Text(json!({ "error": "unknown request" }).to_string().into())).await;
}

/// Fire-and-forget kill of a persistent mux session (local or on `machine`).
pub fn kill_mux_session_async(machine: Option<String>, session_id: String) {
    crate::agl_bridge::runtime().spawn(async move {
        if machine.is_none() && cfg!(unix) {
            let _ = kill_mux_session_remote(&session_id).await;
            return;
        }
        let Ok(mut ws) = crate::agl_bridge::open(machine.as_deref(), SERVICE).await else {
            return;
        };
        let msg = json!({ "kill": { "id": session_id } }).to_string();
        let _ = ws.send(Message::Text(msg.into())).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), ws.next()).await;
        let _ = ws.close().await;
    });
}

/// Direct headless accessors used by `crate::sync` on the host machine (local daemon or VPS).
pub fn list_mux_sessions() -> Vec<MuxMeta> {
    shell::list_sessions()
}

pub fn kill_mux_session(id: &str) -> bool {
    shell::kill_session(id)
}

pub fn send_mux_input(id: &str, text: &str, enter: bool) -> Result<()> {
    shell::send_to_session(id, text, enter)
}

pub fn read_mux_output(id: &str, max_lines: usize, raw: bool) -> Result<(String, MuxMeta)> {
    shell::read_session(id, max_lines, raw)
}

pub fn set_mux_status(params: &Value) -> Result<MuxMeta> {
    shell::set_session_status(params)
}

/// Async headless accessors that transparently target the standalone persistent
/// `codeany pty-daemon` when active (falling back to in-process sessions on
/// Windows or in tests). Never eagerly spawns `pty-daemon` when no sessions exist.
pub async fn list_mux_sessions_remote() -> Vec<MuxMeta> {
    if !use_standalone_daemon() {
        return shell::list_sessions();
    }
    let Some(url) = existing_daemon_url().await else {
        return Vec::new();
    };
    let Ok(reply) = rpc_call(&url, json!({ "list": {} })).await else {
        return Vec::new();
    };
    serde_json::from_value(reply["sessions"].clone()).unwrap_or_default()
}

pub async fn kill_mux_session_remote(id: &str) -> bool {
    if !use_standalone_daemon() {
        return shell::kill_session(id);
    }
    let Some(url) = existing_daemon_url().await else {
        return false;
    };
    rpc_call(&url, json!({ "kill": { "id": id } }))
        .await
        .ok()
        .and_then(|v| v["killed"].as_bool())
        .unwrap_or(false)
}

pub async fn send_mux_input_remote(id: &str, text: &str, enter: bool) -> Result<()> {
    if !use_standalone_daemon() {
        return shell::send_to_session(id, text, enter);
    }
    let url = existing_daemon_url()
        .await
        .with_context(|| format!("terminal session not found: {id}"))?;
    rpc_call(&url, json!({ "send": { "id": id, "text": text, "enter": enter } })).await?;
    Ok(())
}

pub async fn read_mux_output_remote(id: &str, max_lines: usize, raw: bool) -> Result<(String, MuxMeta)> {
    if !use_standalone_daemon() {
        return shell::read_session(id, max_lines, raw);
    }
    let url = existing_daemon_url()
        .await
        .with_context(|| format!("terminal session not found: {id}"))?;
    let reply = rpc_call(
        &url,
        json!({ "read": { "id": id, "lines": max_lines, "raw": raw } }),
    )
    .await?;
    let text = reply["text"].as_str().unwrap_or_default().to_string();
    let meta: MuxMeta = serde_json::from_value(reply["meta"].clone())
        .context("missing session metadata in pty-daemon reply")?;
    Ok((text, meta))
}

pub async fn set_mux_status_remote(params: &Value) -> Result<MuxMeta> {
    if !use_standalone_daemon() {
        return shell::set_session_status(params);
    }
    let url = existing_daemon_url()
        .await
        .context("terminal daemon is not running")?;
    let reply = rpc_call(&url, json!({ "set_status": params })).await?;
    serde_json::from_value(reply["meta"].clone())
        .context("missing session metadata in pty-daemon reply")
}

/// Expand leading `~`, `~/`, or `~\` against this device's user home directory.
fn expand_cwd(raw: &str) -> std::path::PathBuf {
    if raw == "~" {
        return crate::paths::user_home();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return crate::paths::user_home().join(rest.trim_start_matches(['/', '\\']));
    }
    std::path::PathBuf::from(raw)
}

/// Resolve the requested directory, or let the shell start in the user's home.
fn resolve_cwd(open: &Value) -> Result<Option<std::path::PathBuf>> {
    if let Some(raw) = open["cwd"].as_str().filter(|s| !s.is_empty()) {
        let dir = expand_cwd(raw);
        anyhow::ensure!(dir.is_dir(), "Terminal directory is unavailable: {}", dir.display());
        return Ok(Some(dir));
    }
    if let Some(bot) = open["bot"].as_str() {
        crate::desktop_core::check_profile_id(bot)?;
        let dir = crate::paths::bot_dir(bot).join("workspace");
        std::fs::create_dir_all(&dir).with_context(|| format!("Cannot open terminal directory: {}", dir.display()))?;
        return Ok(Some(dir));
    }
    Ok(None)
}

/// A terminal dimension from the wire, within what a PTY takes.
fn cells(value: &Value, default: u16) -> u16 {
    value.as_u64().map(|n| n.clamp(2, 1000) as u16).unwrap_or(default)
}

/// Escape a single argument for Windows `CreateProcessW` (MSVCRT argv rules).
#[cfg(any(windows, test))]
fn escape_windows_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    let bytes = arg.as_bytes();
    let quote = bytes.iter().any(|&c| c == b' ' || c == b'\t') || bytes.is_empty();
    if quote {
        out.push('"');
    }
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else {
            if ch == '"' {
                out.extend(std::iter::repeat_n('\\', backslashes + 1));
            }
            backslashes = 0;
        }
        out.push(ch);
    }
    if quote {
        out.extend(std::iter::repeat_n('\\', backslashes));
        out.push('"');
    }
    out
}

/// Build the Windows shell command line for `CreateProcessW`.
#[cfg(any(windows, test))]
fn build_windows_cmdline(command: Option<&str>) -> String {
    match command {
        Some(cmd) => format!("powershell.exe -NoProfile -Command {}", escape_windows_arg(cmd)),
        None => "powershell.exe".to_string(),
    }
}

/// Merge process environment, restored agent variables, terminal defaults, and
/// session extras into a case-insensitively deduplicated, sorted list suitable
/// for Windows `CREATE_UNICODE_ENVIRONMENT`.
#[cfg(any(windows, test))]
fn build_windows_env_entries(
    base: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    restored: &[(&'static str, Option<std::ffi::OsString>)],
    extra_env: &[(&str, &str)],
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut map: HashMap<String, (std::ffi::OsString, std::ffi::OsString)> = HashMap::new();
    for (k, v) in base {
        let upper = k.to_string_lossy().to_ascii_uppercase();
        if upper == "XDG_ACTIVATION_TOKEN" || upper == "DESKTOP_STARTUP_ID" {
            continue;
        }
        map.entry(upper).or_insert((k, v));
    }
    for (k, v) in restored {
        let upper = k.to_ascii_uppercase();
        match v {
            Some(val) => {
                map.insert(upper, (std::ffi::OsString::from(k), val.clone()));
            }
            None => {
                map.remove(&upper);
            }
        }
    }
    for (k, v) in [
        ("TERM", "xterm-256color"),
        ("COLORTERM", "truecolor"),
        ("TERM_PROGRAM", "codeany"),
    ]
    .into_iter()
    .chain(extra_env.iter().copied())
    {
        map.insert(
            k.to_ascii_uppercase(),
            (std::ffi::OsString::from(k), std::ffi::OsString::from(v)),
        );
    }
    let mut entries: Vec<(String, (std::ffi::OsString, std::ffi::OsString))> =
        map.into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.into_iter().map(|(_, kv)| kv).collect()
}

#[cfg(not(any(unix, windows)))]
mod shell {
    use super::*;

    pub async fn run(
        mut ws: WebSocketStream<TcpStream>,
        _cwd: Option<std::path::PathBuf>,
        _size: (u16, u16),
        _command: Option<String>,
    ) {
        let error = "that device cannot share its terminal yet";
        let _ = ws.send(Message::Text(json!({ "error": error }).to_string().into())).await;
    }

    pub async fn attach(mut ws: WebSocketStream<TcpStream>, _req: &Value) {
        let error = "persistent terminal multiplexer is not available on this platform yet";
        let _ = ws.send(Message::Text(json!({ "error": error }).to_string().into())).await;
    }

    pub fn list_sessions() -> Vec<MuxMeta> {
        Vec::new()
    }

    pub fn kill_session(_id: &str) -> bool {
        false
    }

    pub fn send_to_session(_id: &str, _text: &str, _enter: bool) -> Result<()> {
        anyhow::bail!("persistent terminal multiplexer is not available on this platform yet")
    }

    pub fn read_session(_id: &str, _lines: usize, _raw: bool) -> Result<(String, MuxMeta)> {
        anyhow::bail!("persistent terminal multiplexer is not available on this platform yet")
    }

    pub fn set_session_status(_params: &Value) -> Result<MuxMeta> {
        anyhow::bail!("persistent terminal multiplexer is not available on this platform yet")
    }
}

#[cfg(any(unix, windows))]
mod shell {
    use std::{
        io::{Read as _, Write as _},
        path::PathBuf,
        sync::Mutex,
    };

    use super::*;
    use platform::{PlatformPty, spawn_inner};

    #[cfg(unix)]
    mod platform {
        use std::{
            ffi::{CStr, CString},
            fs::File,
            mem::MaybeUninit,
            os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd},
            os::unix::{ffi::OsStrExt as _, process::CommandExt as _},
            path::{Path, PathBuf},
            process::{Child, Command, Stdio},
            sync::Mutex,
        };

        use anyhow::{Context as _, Result};

        /// Serializes calls to `ptsname(3)`, which returns a static buffer on macOS.
        static PTSNAME_LOCK: Mutex<()> = Mutex::new(());

        fn winsize((cols, rows): (u16, u16)) -> libc::winsize {
            libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: cols.saturating_mul(8),
                ws_ypixel: rows.saturating_mul(16),
            }
        }

        fn set_cloexec(fd: libc::c_int) -> std::io::Result<()> {
            // SAFETY: plain fcntl calls on an owned descriptor.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        }

        /// Open a POSIX PTY controller/user pair directly without registering any
        /// `signal-hook` `SIGCHLD` self-pipe (which deadlocks macOS after 8192
        /// `SIGCHLD`s when the read end is not polled).
        fn open_pty(size: (u16, u16)) -> Result<(OwnedFd, OwnedFd)> {
            // SAFETY: POSIX PTY allocation sequence; every fd is wrapped in OwnedFd immediately.
            let master = unsafe {
                let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
                if fd < 0 {
                    return Err(std::io::Error::last_os_error()).context("posix_openpt");
                }
                OwnedFd::from_raw_fd(fd)
            };
            set_cloexec(master.as_raw_fd()).context("set FD_CLOEXEC on PTY master")?;
            // SAFETY: `master` is a valid open PTY controller fd.
            unsafe {
                if libc::grantpt(master.as_raw_fd()) != 0 {
                    return Err(std::io::Error::last_os_error()).context("grantpt");
                }
                if libc::unlockpt(master.as_raw_fd()) != 0 {
                    return Err(std::io::Error::last_os_error()).context("unlockpt");
                }
            }
            let slave_path = {
                let _guard = PTSNAME_LOCK.lock().unwrap();
                // SAFETY: serialized by `PTSNAME_LOCK` and copied immediately into a CString.
                unsafe {
                    let ptr = libc::ptsname(master.as_raw_fd());
                    if ptr.is_null() {
                        return Err(std::io::Error::last_os_error()).context("ptsname");
                    }
                    CStr::from_ptr(ptr).to_owned()
                }
            };
            // SAFETY: `slave_path` is a NUL-terminated path returned by `ptsname`.
            let slave = unsafe {
                let fd = libc::open(slave_path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
                if fd < 0 {
                    return Err(std::io::Error::last_os_error()).context("open PTY slave");
                }
                OwnedFd::from_raw_fd(fd)
            };
            set_cloexec(slave.as_raw_fd()).context("set FD_CLOEXEC on PTY slave")?;

            let ws = winsize(size);
            // SAFETY: `master` is a valid PTY fd and `ws` is a valid `winsize`.
            unsafe {
                let _ = libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
            }

            #[cfg(any(target_os = "linux", target_os = "macos"))]
            // SAFETY: `master` is a valid PTY fd; configure UTF-8 input mode.
            unsafe {
                let mut termios = MaybeUninit::<libc::termios>::uninit();
                if libc::tcgetattr(master.as_raw_fd(), termios.as_mut_ptr()) == 0 {
                    let mut termios = termios.assume_init();
                    termios.c_iflag |= libc::IUTF8;
                    let _ = libc::tcsetattr(master.as_raw_fd(), libc::TCSANOW, &termios);
                }
            }

            Ok((master, slave))
        }

        struct ShellUser {
            user: String,
            home: String,
            shell: String,
        }

        impl ShellUser {
            fn from_env() -> Result<Self> {
                let mut buf = [0u8; 4096];
                let mut entry = MaybeUninit::<libc::passwd>::uninit();
                let mut res: *mut libc::passwd = std::ptr::null_mut();
                // SAFETY: `getpwuid_r` writes into our stack buffers and sets `res`.
                let pw = unsafe {
                    let uid = libc::getuid();
                    let status = libc::getpwuid_r(
                        uid,
                        entry.as_mut_ptr(),
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                        &mut res,
                    );
                    if status == 0 && !res.is_null() {
                        let entry = entry.assume_init();
                        Some((
                            CStr::from_ptr(entry.pw_name).to_string_lossy().into_owned(),
                            CStr::from_ptr(entry.pw_dir).to_string_lossy().into_owned(),
                            CStr::from_ptr(entry.pw_shell).to_string_lossy().into_owned(),
                        ))
                    } else {
                        None
                    }
                };

                let user = std::env::var("USER")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .or_else(|| pw.as_ref().map(|(u, _, _)| u.clone()))
                    .context("determine user name for shell")?;
                let home = std::env::var("HOME")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .or_else(|| pw.as_ref().map(|(_, h, _)| h.clone()))
                    .context("determine home directory for shell")?;
                let shell = std::env::var("SHELL")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .or_else(|| pw.as_ref().map(|(_, _, s)| s.clone()))
                    .unwrap_or_else(|| "/bin/sh".to_string());

                Ok(Self { user, home, shell })
            }
        }

        #[cfg(not(target_os = "macos"))]
        fn default_shell_command(shell: &str, _user: &str, _home: &str) -> Command {
            Command::new(shell)
        }

        #[cfg(target_os = "macos")]
        fn default_shell_command(shell: &str, user: &str, home: &str) -> Command {
            let shell_name = shell.rsplit('/').next().unwrap_or(shell);
            let quoted_shell = shell.replace('\'', "'\\''");
            let quoted_name = shell_name.replace('\'', "'\\''");
            let exec = format!("exec -a '-{quoted_name}' '{quoted_shell}'");
            let has_home_hushlogin = Path::new(home).join(".hushlogin").exists();
            let flags = if has_home_hushlogin { "-qflp" } else { "-flp" };
            let mut login = Command::new("/usr/bin/login");
            login.args([flags, user, "/bin/zsh", "-fc", &exec]);
            login
        }

        #[cfg(target_os = "macos")]
        fn pid_cwd_macos(pid: libc::pid_t) -> Option<String> {
            if pid <= 0 {
                return None;
            }
            let mut vpi = MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
            let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
            // SAFETY: `vpi` is a zeroed buffer matching `PROC_PIDVNODEPATHINFO`.
            let ret = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDVNODEPATHINFO,
                    0,
                    vpi.as_mut_ptr().cast(),
                    size,
                )
            };
            if ret != size {
                return None;
            }
            // SAFETY: kernel succeeded and wrote a NUL-terminated path into `vip_path` (1024 bytes).
            let vpi = unsafe { vpi.assume_init() };
            let raw_bytes: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    vpi.pvi_cdir.vip_path.as_ptr().cast::<u8>(),
                    std::mem::size_of_val(&vpi.pvi_cdir.vip_path),
                )
            };
            let end = raw_bytes.iter().position(|&b| b == 0).unwrap_or(raw_bytes.len());
            let path = String::from_utf8_lossy(&raw_bytes[..end]).trim().to_string();
            (!path.is_empty()).then_some(path)
        }

        #[cfg(target_os = "macos")]
        fn pgrp_cwd_macos(pgrp: libc::pid_t) -> Option<String> {
            if pgrp <= 0 {
                return None;
            }
            if let Some(cwd) = pid_cwd_macos(pgrp) {
                return Some(cwd);
            }
            let mut pids = [0 as libc::pid_t; 32];
            let buf_bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
            // SAFETY: `pids` is a valid writable buffer of `buf_bytes` bytes.
            let ret = unsafe { libc::proc_listpgrppids(pgrp, pids.as_mut_ptr().cast(), buf_bytes) };
            if ret > 0 {
                let count = (ret as usize) / std::mem::size_of::<libc::pid_t>();
                for &pid in &pids[..count.min(pids.len())] {
                    if let Some(cwd) = pid_cwd_macos(pid) {
                        return Some(cwd);
                    }
                }
            }
            None
        }

        #[cfg(target_os = "macos")]
        fn child_cwd_macos(parent_pid: libc::pid_t) -> Option<String> {
            if parent_pid <= 0 {
                return None;
            }
            let mut pids = [0 as libc::pid_t; 32];
            let buf_bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
            // SAFETY: `pids` is a valid writable buffer of `buf_bytes` bytes.
            let ret = unsafe { libc::proc_listchildpids(parent_pid, pids.as_mut_ptr().cast(), buf_bytes) };
            if ret > 0 {
                let count = (ret as usize) / std::mem::size_of::<libc::pid_t>();
                for &pid in &pids[..count.min(pids.len())] {
                    if let Some(cwd) = pid_cwd_macos(pid) {
                        return Some(cwd);
                    }
                }
            }
            None
        }

        #[cfg(target_os = "linux")]
        fn pid_cwd_linux(pid: libc::pid_t) -> Option<String> {
            if pid <= 0 {
                return None;
            }
            let path = std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?;
            let s = path.to_string_lossy().into_owned();
            (!s.is_empty()).then_some(s)
        }

        pub(super) struct PlatformPty {
            child: Child,
            file: Option<File>,
        }

        impl PlatformPty {
            pub(super) fn pid(&self) -> u32 {
                self.child.id()
            }

            pub(super) fn resize(&self, size: (u16, u16)) {
                if let Some(file) = self.file.as_ref() {
                    let ws = winsize(size);
                    // SAFETY: `file` is an open PTY master fd and `ws` is a valid `winsize`.
                    unsafe {
                        let _ = libc::ioctl(file.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
                    }
                }
            }

            pub(super) fn live_cwd(&self) -> Option<String> {
                let fg_pgrp = self.file.as_ref().and_then(|file| {
                    // SAFETY: `tcgetpgrp` on an open PTY master fd returns the foreground pgrp or -1.
                    let pgrp = unsafe { libc::tcgetpgrp(file.as_raw_fd()) };
                    (pgrp > 0).then_some(pgrp)
                });
                let child_pid = self.child.id() as libc::pid_t;

                #[cfg(target_os = "macos")]
                {
                    if let Some(pgrp) = fg_pgrp {
                        if let Some(cwd) = pgrp_cwd_macos(pgrp) {
                            return Some(cwd);
                        }
                    }
                    if let Some(cwd) = child_cwd_macos(child_pid) {
                        return Some(cwd);
                    }
                    pid_cwd_macos(child_pid)
                }

                #[cfg(target_os = "linux")]
                {
                    if let Some(pgrp) = fg_pgrp {
                        if let Some(cwd) = pid_cwd_linux(pgrp) {
                            return Some(cwd);
                        }
                    }
                    pid_cwd_linux(child_pid)
                }

                #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                {
                    let _ = (fg_pgrp, child_pid);
                    None
                }
            }

            pub(super) fn wait_success(&mut self) -> Option<bool> {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                loop {
                    match self.child.try_wait() {
                        Ok(Some(status)) => return Some(status.success()),
                        Ok(None) if std::time::Instant::now() >= deadline => return None,
                        Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
                        Err(_) => return None,
                    }
                }
            }
        }

        impl Drop for PlatformPty {
            fn drop(&mut self) {
                self.file.take();
                let pid = self.child.id() as libc::pid_t;
                if pid > 0 {
                    // SAFETY: send SIGHUP to the shell session we spawned.
                    unsafe {
                        let _ = libc::kill(-pid, libc::SIGHUP);
                        let _ = libc::kill(pid, libc::SIGHUP);
                    }
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
                loop {
                    match self.child.try_wait() {
                        Ok(Some(_)) | Err(_) => return,
                        Ok(None) if std::time::Instant::now() >= deadline => break,
                        Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
                    }
                }
                if pid > 0 {
                    // SAFETY: escalate to SIGKILL if the shell ignored SIGHUP.
                    unsafe {
                        let _ = libc::kill(-pid, libc::SIGKILL);
                    }
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        pub(super) fn spawn_inner(
            cwd: Option<PathBuf>,
            size: (u16, u16),
            extra_env: &[(&str, &str)],
            command: Option<&str>,
        ) -> Result<(PlatformPty, File, File)> {
            let (master, slave) = open_pty(size)?;
            let user = ShellUser::from_env()?;
            let working_directory = cwd
                .or_else(|| Some(PathBuf::from(&user.home)))
                .and_then(|path| CString::new(path.as_os_str().as_bytes()).ok());

            let mut builder = match command {
                Some(cmd) => {
                    let mut c = Command::new("/bin/sh");
                    c.args(["-c", cmd]);
                    let path = agl::shellenv::path_var();
                    if !path.is_empty() {
                        c.env("PATH", path);
                    }
                    c
                }
                None => default_shell_command(&user.shell, &user.user, &user.home),
            };
            builder.stdin(Stdio::from(slave.try_clone()?));
            builder.stderr(Stdio::from(slave.try_clone()?));
            builder.stdout(Stdio::from(slave));
            builder.env("USER", &user.user);
            builder.env("HOME", &user.home);
            builder.env("TERM", "xterm-256color");
            builder.env("COLORTERM", "truecolor");
            builder.env("TERM_PROGRAM", "codeany");
            for (k, v) in extra_env {
                builder.env(k, v);
            }
            builder.env_remove("XDG_ACTIVATION_TOKEN");
            builder.env_remove("DESKTOP_STARTUP_ID");
            crate::agl_bridge::restore_agent_env(&mut builder);

            // SAFETY: only async-signal-safe syscalls are invoked in `pre_exec`.
            unsafe {
                builder.pre_exec(move || {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if let Some(dir) = working_directory.as_ref() {
                        libc::chdir(dir.as_ptr());
                    }
                    if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    libc::signal(libc::SIGCHLD, libc::SIG_DFL);
                    libc::signal(libc::SIGHUP, libc::SIG_DFL);
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                    libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                    libc::signal(libc::SIGTERM, libc::SIG_DFL);
                    libc::signal(libc::SIGALRM, libc::SIG_DFL);
                    Ok(())
                });
            }

            let child = builder.spawn().context("spawn shell")?;
            let master_file = File::from(master);
            let reader = master_file.try_clone()?;
            let writer = master_file.try_clone()?;
            Ok((PlatformPty { child, file: Some(master_file) }, reader, writer))
        }
    }

    #[cfg(windows)]
    mod platform {
        use std::{
            ffi::{OsStr, OsString, c_void},
            fs::File,
            io::Error,
            mem::size_of,
            os::windows::{
                ffi::OsStrExt as _,
                io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
            },
            path::PathBuf,
            ptr,
            sync::{Arc, Mutex},
        };

        use anyhow::{Context as _, Result};
        use windows_sys::Win32::{
            Foundation::{
                DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, S_OK, STILL_ACTIVE, WAIT_OBJECT_0,
            },
            System::{
                Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole},
                Pipes::CreatePipe,
                Threading::{
                    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
                    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess, INFINITE,
                    InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
                    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
                },
            },
        };

        use super::super::{build_windows_cmdline, build_windows_env_entries};

        struct ConptyHandle {
            handle: Mutex<Option<HPCON>>,
        }

        // SAFETY: Windows HPCON pseudoconsole handles are kernel-backed handles that
        // may be resized or closed from another thread; access is serialized via `Mutex`.
        unsafe impl Send for ConptyHandle {}
        unsafe impl Sync for ConptyHandle {}

        impl ConptyHandle {
            fn new(hpc: HPCON) -> Self {
                Self {
                    handle: Mutex::new(Some(hpc)),
                }
            }

            fn resize(&self, size: (u16, u16)) {
                if let Some(hpc) = *self.handle.lock().unwrap() {
                    let coord = COORD {
                        X: size.0.clamp(2, i16::MAX as u16) as i16,
                        Y: size.1.clamp(2, i16::MAX as u16) as i16,
                    };
                    // SAFETY: `hpc` is a valid HPCON kept alive while locked.
                    unsafe {
                        let _ = ResizePseudoConsole(hpc, coord);
                    }
                }
            }

            fn close(&self) {
                let hpc = self.handle.lock().unwrap().take();
                if let Some(hpc) = hpc {
                    // SAFETY: `hpc` is owned and taken at most once; called outside the lock.
                    unsafe {
                        ClosePseudoConsole(hpc);
                    }
                }
            }
        }

        impl Drop for ConptyHandle {
            fn drop(&mut self) {
                self.close();
            }
        }

        struct AttrListGuard {
            _storage: Vec<usize>,
            ptr: *mut c_void,
        }

        impl AttrListGuard {
            fn new() -> Result<Self> {
                let mut size: usize = 0;
                // SAFETY: querying required attribute list size with null buffer.
                unsafe {
                    InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size);
                }
                anyhow::ensure!(
                    size > 0,
                    "InitializeProcThreadAttributeList size query failed: {}",
                    Error::last_os_error()
                );
                let words = size.div_ceil(size_of::<usize>());
                let mut storage = vec![0usize; words];
                let ptr = storage.as_mut_ptr().cast::<c_void>();
                // SAFETY: `storage` is properly aligned and at least `size` bytes.
                let ok = unsafe { InitializeProcThreadAttributeList(ptr, 1, 0, &mut size) };
                anyhow::ensure!(
                    ok != 0,
                    "InitializeProcThreadAttributeList failed: {}",
                    Error::last_os_error()
                );
                Ok(Self {
                    _storage: storage,
                    ptr,
                })
            }
        }

        impl Drop for AttrListGuard {
            fn drop(&mut self) {
                // SAFETY: `self.ptr` was initialized by `InitializeProcThreadAttributeList`
                // and `_storage` remains alive throughout `Drop::drop`.
                unsafe {
                    DeleteProcThreadAttributeList(self.ptr);
                }
            }
        }

        fn create_pipe() -> Result<(OwnedHandle, OwnedHandle)> {
            let mut read: HANDLE = ptr::null_mut();
            let mut write: HANDLE = ptr::null_mut();
            // SAFETY: `CreatePipe` writes two valid handles on success.
            let ok = unsafe { CreatePipe(&mut read, &mut write, ptr::null(), 0) };
            anyhow::ensure!(ok != 0, "CreatePipe failed: {}", Error::last_os_error());
            // SAFETY: both handles are freshly created and owned by us.
            unsafe {
                Ok((
                    OwnedHandle::from_raw_handle(read),
                    OwnedHandle::from_raw_handle(write),
                ))
            }
        }

        fn duplicate_handle(src: &OwnedHandle) -> Result<OwnedHandle> {
            let mut dup: HANDLE = ptr::null_mut();
            // SAFETY: duplicating a live handle within the current process.
            let ok = unsafe {
                let proc = GetCurrentProcess();
                DuplicateHandle(
                    proc,
                    src.as_raw_handle(),
                    proc,
                    &mut dup,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            anyhow::ensure!(ok != 0, "DuplicateHandle failed: {}", Error::last_os_error());
            // SAFETY: `dup` is a freshly duplicated handle owned by us.
            Ok(unsafe { OwnedHandle::from_raw_handle(dup) })
        }

        fn to_wide_nul(s: &OsStr) -> Vec<u16> {
            s.encode_wide().chain(std::iter::once(0)).collect()
        }

        fn encode_windows_env_block(entries: &[(OsString, OsString)]) -> Vec<u16> {
            let mut block = Vec::new();
            for (k, v) in entries {
                block.extend(k.encode_wide());
                block.push(b'=' as u16);
                block.extend(v.encode_wide());
                block.push(0);
            }
            if block.is_empty() {
                block.push(0);
            }
            block.push(0);
            block
        }

        pub(super) struct PlatformPty {
            process: OwnedHandle,
            pid: u32,
            conpty: Arc<ConptyHandle>,
        }

        impl PlatformPty {
            pub(super) fn pid(&self) -> u32 {
                self.pid
            }

            pub(super) fn resize(&self, size: (u16, u16)) {
                self.conpty.resize(size);
            }

            pub(super) fn live_cwd(&self) -> Option<String> {
                None
            }

            pub(super) fn wait_success(&mut self) -> Option<bool> {
                // SAFETY: `self.process` is a valid process handle.
                let waited = unsafe { WaitForSingleObject(self.process.as_raw_handle(), 2_000) };
                if waited != WAIT_OBJECT_0 {
                    return None;
                }
                let mut code: u32 = 0;
                // SAFETY: `self.process` is a valid process handle.
                let ok = unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) };
                if ok == 0 || code == STILL_ACTIVE as u32 {
                    return None;
                }
                Some(code == 0)
            }
        }

        impl Drop for PlatformPty {
            fn drop(&mut self) {
                // SAFETY: `self.process` is a valid process handle.
                unsafe {
                    let mut code: u32 = 0;
                    if GetExitCodeProcess(self.process.as_raw_handle(), &mut code) != 0
                        && code == STILL_ACTIVE as u32
                    {
                        let _ = TerminateProcess(self.process.as_raw_handle(), 1);
                        let _ = WaitForSingleObject(self.process.as_raw_handle(), 500);
                    }
                }
                self.conpty.close();
            }
        }

        pub(super) fn spawn_inner(
            cwd: Option<PathBuf>,
            size: (u16, u16),
            extra_env: &[(&str, &str)],
            command: Option<&str>,
        ) -> Result<(PlatformPty, File, File)> {
            let (pty_in_read, host_in_write) = create_pipe().context("create PTY input pipe")?;
            let (host_out_read, pty_out_write) = create_pipe().context("create PTY output pipe")?;

            let coord = COORD {
                X: size.0.clamp(2, i16::MAX as u16) as i16,
                Y: size.1.clamp(2, i16::MAX as u16) as i16,
            };
            let mut hpc: HPCON = 0;
            // SAFETY: both pipe handles are valid; `CreatePseudoConsole` duplicates them internally.
            let hr = unsafe {
                CreatePseudoConsole(
                    coord,
                    pty_in_read.as_raw_handle(),
                    pty_out_write.as_raw_handle(),
                    0,
                    &mut hpc,
                )
            };
            anyhow::ensure!(
                hr == S_OK && hpc != 0,
                "CreatePseudoConsole failed: HRESULT 0x{:08x}",
                hr as u32
            );
            let conpty = Arc::new(ConptyHandle::new(hpc));

            // Close our copies of the PTY-side pipe ends immediately so the host
            // reader observes EOF once ConPTY closes after the shell exits.
            drop(pty_in_read);
            drop(pty_out_write);

            let attr_list = AttrListGuard::new()?;
            // SAFETY: `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` takes `hpc` directly as the pointer value.
            let ok = unsafe {
                UpdateProcThreadAttribute(
                    attr_list.ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    hpc as *const c_void,
                    size_of::<HPCON>(),
                    ptr::null_mut(),
                    ptr::null(),
                )
            };
            anyhow::ensure!(
                ok != 0,
                "UpdateProcThreadAttribute failed: {}",
                Error::last_os_error()
            );

            let mut startup_info = STARTUPINFOEXW::default();
            startup_info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            startup_info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup_info.lpAttributeList = attr_list.ptr;

            let cmdline_str = build_windows_cmdline(command);
            let mut cmdline = to_wide_nul(OsStr::new(&cmdline_str));

            let working_dir = cwd.or_else(|| Some(crate::paths::user_home()));
            let cwd_wide = working_dir.as_deref().map(|p| to_wide_nul(p.as_os_str()));

            let env_entries = build_windows_env_entries(
                std::env::vars_os(),
                &crate::agl_bridge::restored_agent_env_pairs(),
                extra_env,
            );
            let env_block = encode_windows_env_block(&env_entries);

            let mut proc_info = PROCESS_INFORMATION::default();
            // SAFETY: all pointers remain valid across `CreateProcessW`; `cmdline` is mutable NUL-terminated UTF-16.
            let ok = unsafe {
                CreateProcessW(
                    ptr::null(),
                    cmdline.as_mut_ptr(),
                    ptr::null(),
                    ptr::null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                    env_block.as_ptr().cast::<c_void>(),
                    cwd_wide.as_ref().map_or(ptr::null(), |w| w.as_ptr()),
                    &startup_info.StartupInfo as *const STARTUPINFOW,
                    &mut proc_info,
                )
            };
            anyhow::ensure!(
                ok != 0,
                "spawn Windows shell failed: {}",
                Error::last_os_error()
            );

            // Close the primary thread handle; we only track the process handle.
            if !proc_info.hThread.is_null() {
                // SAFETY: `hThread` is an owned handle returned by `CreateProcessW`.
                let _ = unsafe { OwnedHandle::from_raw_handle(proc_info.hThread) };
            }
            // SAFETY: `hProcess` is an owned handle returned by `CreateProcessW`.
            let process = unsafe { OwnedHandle::from_raw_handle(proc_info.hProcess) };
            let pid = proc_info.dwProcessId;

            // Close the ConPTY as soon as the shell exits so the blocking reader thread
            // drains any remaining output and observes EOF instead of hanging on conhost.
            if let Ok(wait_proc) = duplicate_handle(&process) {
                let wait_conpty = Arc::clone(&conpty);
                std::thread::spawn(move || {
                    // SAFETY: `wait_proc` is an owned process handle.
                    unsafe {
                        WaitForSingleObject(wait_proc.as_raw_handle(), INFINITE);
                    }
                    wait_conpty.close();
                });
            }

            let reader = File::from(host_out_read);
            let writer = File::from(host_in_write);
            Ok((PlatformPty { process, pid, conpty }, reader, writer))
        }
    }

    /// The default shell (or one-shot command) on a new PTY, with separate reader and writer handles.
    fn spawn(
        cwd: Option<PathBuf>,
        size: (u16, u16),
        extra_env: &[(&str, &str)],
    ) -> Result<(PlatformPty, std::fs::File, std::fs::File)> {
        spawn_inner(cwd, size, extra_env, None)
    }

    pub async fn run(
        ws: WebSocketStream<TcpStream>,
        cwd: Option<PathBuf>,
        size: (u16, u16),
        command: Option<String>,
    ) {
        let (mut sink, mut stream) = ws.split();
        let has_command = command.is_some();
        let (mut pty, mut reader, mut writer) = match spawn_inner(cwd, size, &[], command.as_deref()) {
            Ok(spawned) => spawned,
            Err(err) => {
                let _ = sink.send(Message::Text(json!({ "error": format!("{err:#}") }).to_string().into())).await;
                return;
            }
        };
        let ok_reply = if has_command {
            json!({ "ok": true, "command": true })
        } else {
            json!({ "ok": true })
        };
        if sink.send(Message::Text(ok_reply.to_string().into())).await.is_err() {
            drop(reader);
            drop(writer);
            tokio::task::spawn_blocking(move || drop(pty));
            return;
        }

        // Output: a thread reads the PTY; a full channel holds it back when
        // the other device reads slower than the shell writes.
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
        std::thread::spawn(move || {
            let mut buffer = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buffer) {
                    // The shell and everything it started let go of the PTY.
                    Ok(0) => break,
                    Ok(n) => {
                        if out_tx.blocking_send(buffer[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        // Input: a thread too, so a shell that is not reading cannot stall
        // the connection.
        let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            while let Ok(bytes) = in_rx.recv() {
                if writer.write_all(&bytes).is_err() {
                    break;
                }
            }
        });

        let mut exited_naturally = false;
        loop {
            tokio::select! {
                chunk = out_rx.recv() => match chunk {
                    Some(bytes) => {
                        if !ws_send(&mut sink, Message::Binary(bytes.into())).await {
                            break;
                        }
                    }
                    None => {
                        exited_naturally = true;
                        break;
                    }
                },
                message = stream.next() => match message {
                    Some(Ok(Message::Binary(bytes))) => {
                        if in_tx.send(bytes.to_vec()).is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        let request: Value = serde_json::from_str(&text).unwrap_or_default();
                        let resize = &request["resize"];
                        if resize.is_object() {
                            pty.resize((cells(&resize["cols"], 80), cells(&resize["rows"], 24)));
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if !ws_send(&mut sink, Message::Pong(data)).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
            }
        }
        // Release channels before dropping the PTY so any blocked reader/writer
        // thread unblocks immediately (important for Windows ConPTY teardown).
        drop(out_rx);
        drop(in_tx);
        if exited_naturally {
            let success = tokio::task::spawn_blocking(move || {
                let s = pty.wait_success();
                drop(pty);
                s
            })
            .await
            .ok()
            .flatten();
            let _ = ws_send(&mut sink, Message::Text(json!({ "exit": true, "success": success }).to_string().into())).await;
            ws_close(&mut sink).await;
        } else {
            // Hangs the shell up and waits for it: off the runtime's threads.
            tokio::task::spawn_blocking(move || drop(pty));
        }
    }

    // ---- Persistent Multiplexer Sessions (Rex-style) ------------------------

    #[derive(Clone)]
    enum MuxEvent {
        Output(Vec<u8>),
        Meta(MuxMeta),
        Exit,
    }

    struct MuxState {
        scrollback: MuxScrollback,
        meta: MuxMeta,
        pinned_agent: bool,
        pinned_status: bool,
    }

    struct MuxSession {
        pty: Mutex<Option<PlatformPty>>,
        in_tx: std::sync::mpsc::Sender<Vec<u8>>,
        state: Mutex<MuxState>,
        events: tokio::sync::broadcast::Sender<MuxEvent>,
    }

    impl MuxSession {
        fn spawn(
            id: String,
            cwd: Option<PathBuf>,
            size: (u16, u16),
            initial_command: Option<String>,
        ) -> Result<Arc<Self>> {
            let extra_env = [("CODEANY_PANE_ID", id.as_str()), ("CODEANY_TERM_MUX", "1")];
            let (pty, mut reader, mut writer) = spawn(cwd.clone(), size, &extra_env)?;
            let pid = pty.pid();

            let (in_tx, in_rx) = std::sync::mpsc::channel::<Vec<u8>>();
            if let Some(cmd) = initial_command.filter(|c| !c.trim().is_empty()) {
                let _ = in_tx.send(format!("{cmd}\r").into_bytes());
            }
            std::thread::spawn(move || {
                while let Ok(bytes) = in_rx.recv() {
                    if writer.write_all(&bytes).is_err() {
                        break;
                    }
                }
            });

            let now = now_epoch_secs();
            let meta = MuxMeta {
                id: id.clone(),
                cwd: cwd.map(|p| p.display().to_string()),
                title: None,
                agent: None,
                status: None,
                status_kind: None,
                exited: false,
                pid,
                created_at: now,
                last_output_at: now,
            };
            let (events, _) = tokio::sync::broadcast::channel(2048);
            let session = Arc::new(Self {
                pty: Mutex::new(Some(pty)),
                in_tx,
                state: Mutex::new(MuxState {
                    scrollback: MuxScrollback::new(size),
                    meta,
                    pinned_agent: false,
                    pinned_status: false,
                }),
                events,
            });

            // Background idle-state & live-cwd watcher: runs inside headless `codeany serve`
            // (including on VPS with zero clients attached) so `working` panes
            // automatically transition to `waiting` (blocked) or `done` once output settles,
            // and `meta.cwd` tracks `cd` even when the shell does not emit OSC 7.
            let weak_idle = Arc::downgrade(&session);
            crate::agl_bridge::runtime().spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    let Some(sess) = weak_idle.upgrade() else { break };
                    let probed_cwd = sess.probe_live_cwd();
                    let meta_changed = {
                        let mut state = sess.state.lock().unwrap();
                        if state.meta.exited {
                            break;
                        }
                        let mut changed = false;
                        if let Some(cwd) = probed_cwd {
                            if state.meta.cwd.as_deref() != Some(cwd.as_str()) {
                                state.meta.cwd = Some(cwd);
                                changed = true;
                            }
                        }
                        let quiet_secs = now_epoch_secs().saturating_sub(state.meta.last_output_at);
                        if !state.pinned_status
                            && state.meta.status_kind.as_deref() == Some("working")
                            && quiet_secs >= 3
                        {
                            let tail_bytes = state.scrollback.tail_bytes(4096);
                            let tail = strip_ansi(&tail_bytes);
                            if looks_like_approval_prompt(&tail) {
                                state.meta.status_kind = Some("waiting".into());
                                state.meta.status = Some("Needs approval".into());
                                changed = true;
                            } else if state.meta.agent.is_some() || looks_like_done_cue(&tail) {
                                state.meta.status_kind = Some("done".into());
                                state.meta.status = Some("Done".into());
                                changed = true;
                            } else {
                                state.meta.status_kind = None;
                                state.meta.status = None;
                                changed = true;
                            }
                        }
                        changed.then(|| state.meta.clone())
                    };
                    if let Some(meta) = meta_changed {
                        let _ = sess.events.send(MuxEvent::Meta(meta));
                    }
                }
            });

            // Background reader stays alive for the lifetime of the shell,
            // completely independent of attached UI clients.
            let weak = Arc::downgrade(&session);
            std::thread::spawn(move || {
                let mut buffer = [0u8; 32 * 1024];
                let mut last_heuristic_scan =
                    std::time::Instant::now() - std::time::Duration::from_millis(250);
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            let Some(sess) = weak.upgrade() else { break };
                            let chunk = buffer[..n].to_vec();
                            let has_osc = chunk.windows(2).any(|w| w == b"\x1b]");
                            let osc_title = if has_osc { extract_osc_title(&chunk) } else { None };
                            let osc_cwd = if has_osc { extract_osc_cwd(&chunk) } else { None };
                            let osc_note = if has_osc { extract_osc_notification(&chunk) } else { None };

                            // Throttle ANSI-stripping + heuristic agent/status scans to <= 4Hz
                            // so rapid command output / agent streaming never burns CPU in the
                            // PTY reader thread.
                            let run_heuristics = last_heuristic_scan.elapsed()
                                >= std::time::Duration::from_millis(250);
                            let probed_cwd = if osc_cwd.is_none() && run_heuristics {
                                sess.probe_live_cwd()
                            } else {
                                None
                            };
                            let (detected_from_chunk, working_cue, approval_cue, done_cue, clean_len) =
                                if run_heuristics {
                                    last_heuristic_scan = std::time::Instant::now();
                                    let tail_slice = if chunk.len() > 2048 {
                                        &chunk[chunk.len() - 2048..]
                                    } else {
                                        &chunk[..]
                                    };
                                    let clean_chunk = strip_ansi(tail_slice);
                                    let len = clean_chunk.trim().len();
                                    (
                                        detect_agent_from_text(&clean_chunk),
                                        looks_like_working_chunk(&clean_chunk),
                                        looks_like_approval_prompt(&clean_chunk),
                                        looks_like_done_cue(&clean_chunk),
                                        len,
                                    )
                                } else {
                                    (None, false, false, false, 0)
                                };

                            {
                                let mut state = sess.state.lock().unwrap();
                                state.meta.last_output_at = now_epoch_secs();
                                state.scrollback.push(&chunk, MUX_SCROLLBACK_BYTES);

                                let mut changed = false;
                                if let Some(cwd) = osc_cwd.or(probed_cwd) {
                                    if state.meta.cwd.as_deref() != Some(cwd.as_str()) {
                                        state.meta.cwd = Some(cwd);
                                        changed = true;
                                    }
                                }
                                if let Some(title) = osc_title {
                                    if state.meta.title.as_deref() != Some(title.as_str()) {
                                        state.meta.title = Some(title.clone());
                                        changed = true;
                                    }
                                    if !state.pinned_agent {
                                        let by_title = detect_agent_from_text(&title).map(str::to_string);
                                        if by_title.is_some() && state.meta.agent != by_title {
                                            state.meta.agent = by_title;
                                            changed = true;
                                        }
                                    }
                                }
                                if !state.pinned_agent && state.meta.agent.is_none() {
                                    if let Some(agent) = detected_from_chunk {
                                        state.meta.agent = Some(agent.to_string());
                                        changed = true;
                                    }
                                }
                                // Zero-config automatic agent status engine (OSC notifications + output cues)
                                if !state.pinned_status && (osc_note.is_some() || run_heuristics) {
                                    let next_status: Option<(&str, Option<String>)> = if let Some(note) = osc_note {
                                        let (kind, label) = classify_osc_notification(&note);
                                        Some((kind, Some(label)))
                                    } else if approval_cue {
                                        Some(("waiting", Some("Needs approval".into())))
                                    } else if done_cue {
                                        Some(("done", Some("Done".into())))
                                    } else if working_cue
                                        || (state.meta.agent.is_some() && clean_len >= 24)
                                    {
                                        Some(("working", None))
                                    } else {
                                        None
                                    };
                                    if let Some((kind, text)) = next_status {
                                        if state.meta.status_kind.as_deref() != Some(kind)
                                            || state.meta.status != text
                                        {
                                            state.meta.status_kind = Some(kind.to_string());
                                            state.meta.status = text;
                                            changed = true;
                                        }
                                    }
                                }
                                // Broadcast while holding `state` so `snapshot_and_subscribe`
                                // never duplicates or drops bytes around attach boundaries.
                                let _ = sess.events.send(MuxEvent::Output(chunk));
                                if changed {
                                    let _ = sess.events.send(MuxEvent::Meta(state.meta.clone()));
                                }
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                if let Some(sess) = weak.upgrade() {
                    let meta = {
                        let mut state = sess.state.lock().unwrap();
                        state.meta.exited = true;
                        if !state.pinned_status {
                            state.meta.status_kind = None;
                            state.meta.status = None;
                        }
                        state.meta.clone()
                    };
                    let _ = sess.events.send(MuxEvent::Meta(meta));
                    let _ = sess.events.send(MuxEvent::Exit);
                }
            });

            Ok(session)
        }

        /// User interacted with the terminal: clear auto-generated `waiting`/`done`
        /// badges so they don't stay stale after the user responds.
        fn on_user_input(&self) {
            let meta_changed = {
                let mut state = self.state.lock().unwrap();
                if !state.pinned_status
                    && matches!(state.meta.status_kind.as_deref(), Some("waiting" | "done"))
                {
                    state.meta.status_kind = None;
                    state.meta.status = None;
                    Some(state.meta.clone())
                } else {
                    None
                }
            };
            if let Some(meta) = meta_changed {
                let _ = self.events.send(MuxEvent::Meta(meta));
            }
        }

        fn probe_live_cwd(&self) -> Option<String> {
            self.pty
                .lock()
                .unwrap()
                .as_ref()
                .and_then(PlatformPty::live_cwd)
        }

        fn resize(&self, size: (u16, u16)) {
            {
                let mut state = self.state.lock().unwrap();
                state.scrollback.record_resize(size);
            }
            if let Some(pty) = self.pty.lock().unwrap().as_ref() {
                pty.resize(size);
            }
        }

        fn snapshot_and_subscribe(
            &self,
        ) -> (tokio::sync::broadcast::Receiver<MuxEvent>, ReplaySnapshot, MuxMeta) {
            let probed_cwd = self.probe_live_cwd();
            let mut state = self.state.lock().unwrap();
            if !state.meta.exited {
                if let Some(cwd) = probed_cwd {
                    state.meta.cwd = Some(cwd);
                }
            }
            let rx = self.events.subscribe();
            let replay = state.scrollback.snapshot();
            (rx, replay, state.meta.clone())
        }

        fn snapshot(&self) -> (Vec<u8>, MuxMeta) {
            let probed_cwd = self.probe_live_cwd();
            let mut state = self.state.lock().unwrap();
            if !state.meta.exited {
                if let Some(cwd) = probed_cwd {
                    state.meta.cwd = Some(cwd);
                }
            }
            (state.scrollback.snapshot().bytes, state.meta.clone())
        }

        fn meta(&self) -> MuxMeta {
            let probed_cwd = self.probe_live_cwd();
            let mut state = self.state.lock().unwrap();
            if !state.meta.exited {
                if let Some(cwd) = probed_cwd {
                    state.meta.cwd = Some(cwd);
                }
            }
            state.meta.clone()
        }

        fn terminate(&self) {
            if let Some(pty) = self.pty.lock().unwrap().take() {
                tokio::task::spawn_blocking(move || drop(pty));
            }
        }
    }

    static MUX_SESSIONS: LazyLock<Mutex<HashMap<String, Arc<MuxSession>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    fn get_or_create_session(
        id: &str,
        cwd: Option<PathBuf>,
        size: (u16, u16),
        restart: bool,
        command: Option<String>,
    ) -> Result<(Arc<MuxSession>, bool)> {
        let existing = {
            let mut map = MUX_SESSIONS.lock().unwrap();
            if restart {
                if let Some(old) = map.remove(id) {
                    old.terminate();
                }
                None
            } else {
                map.get(id).cloned()
            }
        };
        if let Some(session) = existing {
            return Ok((session, true));
        }
        let session = MuxSession::spawn(id.to_string(), cwd, size, command)?;
        MUX_SESSIONS
            .lock()
            .unwrap()
            .insert(id.to_string(), session.clone());
        Ok((session, false))
    }

    pub async fn attach(ws: WebSocketStream<TcpStream>, req: &Value) {
        let (mut sink, mut stream) = ws.split();
        let id = req["id"].as_str().unwrap_or("").trim().to_string();
        if id.is_empty() {
            let _ = sink
                .send(Message::Text(json!({ "error": "missing session id" }).to_string().into()))
                .await;
            return;
        }
        let cwd = match resolve_cwd(req) {
            Ok(cwd) => cwd,
            Err(err) => {
                let _ = sink
                    .send(Message::Text(json!({ "error": format!("{err:#}") }).to_string().into()))
                    .await;
                return;
            }
        };
        let explicit_size = req.get("cols").and_then(Value::as_u64).is_some()
            && req.get("rows").and_then(Value::as_u64).is_some();
        let size = (cells(&req["cols"], 80), cells(&req["rows"], 24));
        let restart = req["restart"].as_bool().unwrap_or(false);
        let command = req["command"].as_str().map(ToOwned::to_owned);

        let (session, reattached) = match get_or_create_session(&id, cwd, size, restart, command) {
            Ok(res) => res,
            Err(err) => {
                let _ = sink
                    .send(Message::Text(json!({ "error": format!("{err:#}") }).to_string().into()))
                    .await;
                return;
            }
        };

        // Subscribe atomically with the scrollback snapshot so no live bytes are lost or duplicated.
        let (mut rx, replay, meta) = session.snapshot_and_subscribe();
        let exited = meta.exited;
        let replay_resizes: Vec<[usize; 3]> = replay
            .resizes
            .iter()
            .map(|&(offset, c, r)| [offset, c as usize, r as usize])
            .collect();
        let ok = json!({
            "ok": true,
            "reattached": reattached,
            "exited": exited,
            "meta": meta,
            "cols": replay.current_size.0,
            "rows": replay.current_size.1,
            "replay_bytes": replay.bytes.len(),
            "replay_cols": replay.initial_size.0,
            "replay_rows": replay.initial_size.1,
            "replay_resizes": replay_resizes,
        });
        if !ws_send(&mut sink, Message::Text(ok.to_string().into())).await {
            return;
        }
        if !replay.bytes.is_empty() && !ws_send(&mut sink, Message::Binary(replay.bytes.into())).await {
            return;
        }
        if exited {
            let _ = ws_send(&mut sink, Message::Text(json!({ "exit": true }).to_string().into())).await;
            return;
        }
        if reattached && explicit_size {
            session.resize(size);
        }

        let mut out_batch: Vec<u8> = Vec::with_capacity(64 * 1024);
        loop {
            tokio::select! {
                event = rx.recv() => match event {
                    Ok(MuxEvent::Output(bytes)) => {
                        out_batch.clear();
                        out_batch.extend_from_slice(&bytes);
                        let mut pending_meta: Option<MuxMeta> = None;
                        let mut saw_exit = false;
                        // Coalesce immediately-available output chunks into a single WS binary
                        // frame to cut framing overhead during heavy agent/command output.
                        while out_batch.len() < 64 * 1024 {
                            match rx.try_recv() {
                                Ok(MuxEvent::Output(more)) => out_batch.extend_from_slice(&more),
                                Ok(MuxEvent::Meta(meta)) => pending_meta = Some(meta),
                                Ok(MuxEvent::Exit) => {
                                    saw_exit = true;
                                    break;
                                }
                                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => continue,
                                Err(_) => break,
                            }
                        }
                        if !ws_send(&mut sink, Message::Binary(out_batch.clone().into())).await {
                            break;
                        }
                        if let Some(meta) = pending_meta {
                            let msg = json!({ "meta": meta }).to_string();
                            if !ws_send(&mut sink, Message::Text(msg.into())).await {
                                break;
                            }
                        }
                        if saw_exit {
                            let _ = ws_send(&mut sink, Message::Text(json!({ "exit": true }).to_string().into())).await;
                            ws_close(&mut sink).await;
                            break;
                        }
                    }
                    Ok(MuxEvent::Meta(meta)) => {
                        let msg = json!({ "meta": meta }).to_string();
                        if !ws_send(&mut sink, Message::Text(msg.into())).await {
                            break;
                        }
                    }
                    Ok(MuxEvent::Exit) => {
                        let _ = ws_send(&mut sink, Message::Text(json!({ "exit": true }).to_string().into())).await;
                        ws_close(&mut sink).await;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                message = stream.next() => match message {
                    Some(Ok(Message::Binary(bytes))) => {
                        session.on_user_input();
                        if session.in_tx.send(bytes.to_vec()).is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        let request: Value = serde_json::from_str(&text).unwrap_or_default();
                        let resize = &request["resize"];
                        if resize.is_object() {
                            session.resize((cells(&resize["cols"], 80), cells(&resize["rows"], 24)));
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if !ws_send(&mut sink, Message::Pong(data)).await {
                            break;
                        }
                    }
                    // Detach cleanly: the background MuxSession stays alive!
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                },
            }
        }
    }

    pub fn list_sessions() -> Vec<MuxMeta> {
        let map = MUX_SESSIONS.lock().unwrap();
        let mut out: Vec<MuxMeta> = map.values().map(|s| s.meta()).collect();
        out.sort_by_key(|m| m.created_at);
        out
    }

    pub fn kill_session(id: &str) -> bool {
        let removed = MUX_SESSIONS.lock().unwrap().remove(id);
        if let Some(session) = removed {
            session.terminate();
            true
        } else {
            false
        }
    }

    pub fn send_to_session(id: &str, text: &str, enter: bool) -> Result<()> {
        let session = MUX_SESSIONS
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .with_context(|| format!("terminal session not found: {id}"))?;
        let mut bytes = text.as_bytes().to_vec();
        if enter {
            bytes.push(b'\r');
        }
        session.on_user_input();
        session
            .in_tx
            .send(bytes)
            .map_err(|_| anyhow::anyhow!("terminal session has exited: {id}"))
    }

    pub fn read_session(id: &str, max_lines: usize, raw: bool) -> Result<(String, MuxMeta)> {
        let session = MUX_SESSIONS
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .with_context(|| format!("terminal session not found: {id}"))?;
        let (buf, meta) = session.snapshot();
        let full = if raw {
            String::from_utf8_lossy(&buf).into_owned()
        } else {
            strip_ansi(&buf)
        };
        let lines: Vec<&str> = full.lines().collect();
        let start = lines.len().saturating_sub(max_lines);
        Ok((lines[start..].join("\n"), meta))
    }

    pub fn set_session_status(params: &Value) -> Result<MuxMeta> {
        let id = params["id"].as_str().unwrap_or("").trim();
        anyhow::ensure!(!id.is_empty(), "missing session id");
        let session = MUX_SESSIONS
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .with_context(|| format!("terminal session not found: {id}"))?;
        let meta = {
            let mut state = session.state.lock().unwrap();
            if let Some(status) = params.get("status") {
                state.meta.status = status.as_str().filter(|s| !s.is_empty()).map(ToOwned::to_owned);
                state.pinned_status = state.meta.status.is_some() || state.meta.status_kind.is_some();
            }
            if let Some(kind) = params.get("kind") {
                state.meta.status_kind = kind.as_str().filter(|s| !s.is_empty()).map(ToOwned::to_owned);
                state.pinned_status = state.meta.status.is_some() || state.meta.status_kind.is_some();
            }
            if let Some(title) = params.get("title").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                state.meta.title = Some(title.to_string());
            }
            if let Some(agent) = params.get("agent") {
                let next = agent.as_str().filter(|s| !s.is_empty()).map(ToOwned::to_owned);
                state.pinned_agent = next.is_some();
                state.meta.agent = next;
            }
            state.meta.clone()
        };
        let _ = session.events.send(MuxEvent::Meta(meta.clone()));
        Ok(meta)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Read output until `needle` shows up in it.
    async fn read_until<S>(ws: &mut S, needle: &str) -> String
    where
        S: futures::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        let mut seen = String::new();
        while !seen.contains(needle) {
            match ws.next().await {
                Some(Ok(Message::Binary(bytes))) => seen.push_str(&String::from_utf8_lossy(&bytes)),
                Some(Ok(Message::Text(text))) => seen.push_str(&text),
                other => panic!("the shell stopped before `{needle}`: {other:?}\n{seen}"),
            }
        }
        seen
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_shell_opens_in_the_folder_runs_and_exits() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let url = server_url().await.unwrap();
        // Without the token there is no shell.
        assert!(tokio_tungstenite::connect_async(url.split('?').next().unwrap()).await.is_err());

        let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
        let open = json!({ "open": { "cwd": dir, "cols": 100, "rows": 30 } });
        ws.send(Message::Text(open.to_string().into())).await.unwrap();
        let all = async {
            assert!(read_until(&mut ws, "ok").await.contains(r#""ok":true"#));
            // The arithmetic keeps the typed command's echo from matching.
            ws.send(Message::Binary(b"echo pty-$((40+2)); pwd; stty size\r".to_vec().into())).await.unwrap();
            let out = read_until(&mut ws, "30 100").await;
            assert!(out.contains("pty-42"), "{out}");
            assert!(out.contains(dir.to_str().unwrap()), "{out}");
            ws.send(Message::Text(json!({ "resize": { "cols": 90, "rows": 20 } }).to_string().into())).await.unwrap();
            ws.send(Message::Binary(b"stty size\r".to_vec().into())).await.unwrap();
            read_until(&mut ws, "20 90").await;
            ws.send(Message::Binary(b"exit\r".to_vec().into())).await.unwrap();
            read_until(&mut ws, r#""exit":true"#).await;
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), all).await.expect("the shell answers in time");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn open_shell_does_not_deadlock_on_sigchld_flood() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let url = server_url().await.unwrap();
        let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
        let open = json!({ "open": { "cwd": dir, "cols": 80, "rows": 24 } });
        ws.send(Message::Text(open.to_string().into())).await.unwrap();
        let all = async {
            assert!(read_until(&mut ws, "ok").await.contains(r#""ok":true"#));
            // Previously, alacritty_terminal registered a signal-hook SIGCHLD
            // UnixStream pair whose 8192-byte buffer filled and deadlocked macOS.
            for _ in 0..9000 {
                // SAFETY: raising SIGCHLD in-process is harmless when ignored/non-blocking.
                unsafe {
                    libc::raise(libc::SIGCHLD);
                }
            }
            ws.send(Message::Binary(b"echo still-alive\r".to_vec().into())).await.unwrap();
            read_until(&mut ws, "still-alive").await;
            ws.send(Message::Binary(b"exit\r".to_vec().into())).await.unwrap();
            read_until(&mut ws, r#""exit":true"#).await;
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), all).await.expect("shell survived SIGCHLD flood");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mux_session_tracks_live_cwd_after_cd() {
        let base = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("codeany-pty-cwd-{}", uuid::Uuid::new_v4()));
        let sub = base.join("sub dir");
        std::fs::create_dir_all(&sub).unwrap();
        let session_id = format!("test-cwd-{}", uuid::Uuid::new_v4());

        let url = server_url().await.unwrap();
        let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
        let attach = json!({
            "attach": {
                "id": session_id,
                "cwd": base,
                "cols": 100,
                "rows": 30
            }
        });
        ws.send(Message::Text(attach.to_string().into())).await.unwrap();

        let expected = sub.to_string_lossy().into_owned();
        let flow = async {
            assert!(read_until(&mut ws, r#""ok":true"#).await.contains(r#""ok":true"#));
            let cmd = format!("cd '{}' && echo CWD_READY_42\r", sub.display());
            ws.send(Message::Binary(cmd.into_bytes().into())).await.unwrap();
            read_until(&mut ws, "CWD_READY_42").await;

            // Wait briefly for live cwd probe / OSC 7 update to reflect in mux metadata.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut latest_cwd = None;
            while std::time::Instant::now() < deadline {
                let sessions = list_mux_sessions();
                if let Some(meta) = sessions.into_iter().find(|m| m.id == session_id) {
                    latest_cwd = meta.cwd.clone();
                    if latest_cwd.as_deref() == Some(expected.as_str()) {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert_eq!(latest_cwd.as_deref(), Some(expected.as_str()));
        };
        let res = tokio::time::timeout(std::time::Duration::from_secs(20), flow).await;
        kill_mux_session(&session_id);
        let _ = std::fs::remove_dir_all(&base);
        res.expect("mux session tracks live cwd in time");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mux_reattach_reports_replay_dimensions_and_resize_checkpoints() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let session_id = format!("test-replay-dim-{}", uuid::Uuid::new_v4().simple());
        let url = server_url().await.unwrap();

        let (mut ws1, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
        let attach1 = json!({
            "attach": {
                "id": session_id,
                "cwd": dir,
                "cols": 129,
                "rows": 45
            }
        });
        ws1.send(Message::Text(attach1.to_string().into())).await.unwrap();

        let flow = async {
            assert!(read_until(&mut ws1, r#""ok":true"#).await.contains(r#""ok":true"#));
            ws1.send(Message::Binary(b"echo STEP_ONE_$((20+22))\r".to_vec().into())).await.unwrap();
            read_until(&mut ws1, "STEP_ONE_42").await;

            ws1.send(Message::Text(json!({ "resize": { "cols": 81, "rows": 27 } }).to_string().into())).await.unwrap();
            ws1.send(Message::Binary(b"stty size; echo STEP_TWO_$((10+11))\r".to_vec().into())).await.unwrap();
            let out2 = read_until(&mut ws1, "STEP_TWO_21").await;
            assert!(out2.contains("27 81"), "expected resized stty size in output: {out2}");
            let _ = ws1.close(None).await;

            // Reattach with a new client and verify the daemon sends exact replay dimension metadata.
            let (mut ws2, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
            let attach2 = json!({
                "attach": {
                    "id": session_id,
                    "cwd": dir,
                    "cols": 81,
                    "rows": 27
                }
            });
            ws2.send(Message::Text(attach2.to_string().into())).await.unwrap();

            let reply_text = match ws2.next().await {
                Some(Ok(Message::Text(t))) => t.to_string(),
                other => panic!("expected attach ok reply, got {other:?}"),
            };
            let reply: Value = serde_json::from_str(&reply_text).unwrap();
            assert_eq!(reply["ok"].as_bool(), Some(true));
            assert_eq!(reply["reattached"].as_bool(), Some(true));
            assert_eq!(reply["replay_cols"].as_u64(), Some(129));
            assert_eq!(reply["replay_rows"].as_u64(), Some(45));
            assert_eq!(reply["cols"].as_u64(), Some(81));
            assert_eq!(reply["rows"].as_u64(), Some(27));
            let replay_bytes = reply["replay_bytes"].as_u64().unwrap_or(0) as usize;
            assert!(replay_bytes > 0, "expected non-empty replay_bytes: {reply}");
            let resizes = reply["replay_resizes"].as_array().expect("replay_resizes array");
            assert!(
                resizes.iter().any(|r| {
                    r.as_array().is_some_and(|a| {
                        a.len() == 3
                            && a[0].as_u64().is_some_and(|off| (off as usize) > 0 && (off as usize) < replay_bytes)
                            && a[1].as_u64() == Some(81)
                            && a[2].as_u64() == Some(27)
                    })
                }),
                "expected (offset, 81, 27) checkpoint in replay_resizes: {reply}"
            );

            let replay_frame = match ws2.next().await {
                Some(Ok(Message::Binary(b))) => b,
                other => panic!("expected replay binary frame, got {other:?}"),
            };
            assert_eq!(replay_frame.len(), replay_bytes);
            let _ = ws2.close(None).await;
        };
        let res = tokio::time::timeout(std::time::Duration::from_secs(20), flow).await;
        kill_mux_session(&session_id);
        res.expect("mux reattach reports replay dimensions in time");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mux_attach_replies_pong_to_ping() {
        let session_id = format!("test-ping-{}", uuid::Uuid::new_v4());
        let url = server_url().await.unwrap();
        let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
        let attach = json!({
            "attach": {
                "id": session_id,
                "cols": 80,
                "rows": 24,
            }
        });
        ws.send(Message::Text(attach.to_string().into())).await.unwrap();

        let flow = async {
            assert!(read_until(&mut ws, r#""ok":true"#).await.contains(r#""ok":true"#));
            let payload = b"ka-ping".to_vec();
            ws.send(Message::Ping(payload.clone().into())).await.unwrap();
            loop {
                match ws.next().await {
                    Some(Ok(Message::Pong(got))) => {
                        assert_eq!(got.as_ref(), payload.as_slice());
                        break;
                    }
                    Some(Ok(Message::Binary(_))) | Some(Ok(Message::Text(_))) => continue,
                    other => panic!("expected Pong before stream ended, got {other:?}"),
                }
            }
            let _ = ws.close(None).await;
        };
        let res = tokio::time::timeout(std::time::Duration::from_secs(10), flow).await;
        kill_mux_session(&session_id);
        res.expect("mux attach replies to Ping with Pong");
    }

    #[test]
    fn extracts_osc7_cwd_with_percent_encoding() {
        assert_eq!(
            extract_osc_cwd(b"\x1b]7;file://mini.local/Users/idoubi/code/my%20app/\x07").as_deref(),
            Some("/Users/idoubi/code/my app")
        );
        assert_eq!(
            extract_osc_cwd(b"\x1b]7;file:///tmp/demo\x1b\\").as_deref(),
            Some("/tmp/demo")
        );
        assert_eq!(
            extract_osc_cwd(b"\x1b]7;file://host/\x07").as_deref(),
            Some("/")
        );
        assert_eq!(
            extract_osc_cwd(b"\x1b]0;title\x07\x1b]7;file://h/a\x07\x1b]7;file://h/b\x07").as_deref(),
            Some("/b")
        );
    }
}

#[cfg(test)]
mod resolve_tests {
    use super::*;

    #[test]
    fn expands_tilde_and_reports_an_unavailable_directory() {
        let home = crate::paths::user_home();
        assert_eq!(expand_cwd("~"), home);
        assert_eq!(expand_cwd("~/code/app"), home.join("code/app"));
        assert_eq!(expand_cwd(r"~\code\app"), home.join(r"code\app"));
        assert_eq!(expand_cwd("/tmp/demo"), std::path::PathBuf::from("/tmp/demo"));

        assert_eq!(resolve_cwd(&json!({ "cwd": "~", "bot": "another-bot" })).unwrap(), Some(home));
        assert_eq!(resolve_cwd(&json!({ "cwd": "" })).unwrap(), None);
        let missing = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        assert!(resolve_cwd(&json!({ "cwd": missing })).unwrap_err().to_string().contains(missing.to_str().unwrap()));
        assert!(resolve_cwd(&json!({ "bot": "../escape" })).is_err());
    }

    #[test]
    fn detects_agents_and_strips_ansi() {
        assert_eq!(detect_agent_from_text("Claude Code — Opus"), Some("claude"));
        assert_eq!(detect_agent_from_text("OpenAI Codex (v0.174.0)"), Some("codex"));
        assert_eq!(detect_agent_from_text("Antigravity ~"), Some("antigravity"));
        assert_eq!(detect_agent_from_text("$ agy"), Some("antigravity"));
        assert_eq!(detect_agent_from_text("zsh ~"), None);

        let raw = b"\x1b]0;Claude Code\x07\x1b[32mhello\x1b[0m\r\nworld\rhi";
        assert_eq!(extract_osc_title(raw).as_deref(), Some("Claude Code"));
        assert_eq!(strip_ansi(raw), "hello\nhi");

        // OSC 9 / 777 / 99 notification parsing & status classification
        assert_eq!(
            extract_osc_notification(b"\x1b]9;Claude needs permission to run bash\x07").as_deref(),
            Some("Claude needs permission to run bash")
        );
        assert_eq!(
            extract_osc_notification(b"\x1b]9;4;1;50\x07"),
            None
        );
        assert_eq!(
            extract_osc_notification(b"\x1b]9;9;\"C:\\Users\\demo\"\x07"),
            None
        );
        assert_eq!(
            extract_osc_cwd(b"\x1b]9;9;\"C:\\Users\\demo\\\"\x07").as_deref(),
            Some("C:\\Users\\demo")
        );
        assert_eq!(
            extract_osc_cwd(b"\x1b]7;file:///C:/Users/my%20app/\x07").as_deref(),
            Some("C:/Users/my app")
        );
        assert_eq!(
            extract_osc_notification(b"\x1b]777;notify;Codex;Task finished\x07").as_deref(),
            Some("Task finished")
        );
        assert_eq!(
            extract_osc_notification(b"\x1b]99;i=1:d=0;Waiting for input\x1b\\").as_deref(),
            Some("Waiting for input")
        );
        assert_eq!(classify_osc_notification("Claude needs permission").0, "waiting");
        assert_eq!(classify_osc_notification("Task finished").0, "done");

        // Output heuristics
        assert!(looks_like_working_chunk("⠋ Thinking..."));
        assert!(looks_like_approval_prompt("Do you want to proceed?\n1. Yes, allow once"));
        assert!(looks_like_done_cue("* Sautéed for 2s · done 12:22"));
    }

    #[test]
    fn daemon_info_serialization_preserves_protocol_and_endpoint() {
        let info = DaemonInfo {
            pid: std::process::id(),
            port: 41234,
            token: "secret-token".into(),
            protocol: DAEMON_PROTOCOL,
            version: "0.1.39".into(),
        };
        let bytes = serde_json::to_vec(&info).unwrap();
        let parsed: DaemonInfo = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.pid, info.pid);
        assert_eq!(parsed.port, 41234);
        assert_eq!(parsed.token, "secret-token");
        assert_eq!(parsed.protocol, DAEMON_PROTOCOL);
    }

    #[test]
    fn evicted_dec_modes_preserves_tui_mouse_and_alt_screen_across_scrollback_overflow() {
        let mut scrollback = VecDeque::new();
        let mut evicted = EvictedDecModes::default();

        // Within capacity: no bytes evicted, so replay needs no synthetic prefix.
        push_mux_scrollback(
            &mut scrollback,
            &mut evicted,
            b"\x1b[?1049h\x1b[?1000;1002;1006h\x1b[?2004hhello",
            128,
        );
        assert!(evicted.prefix_bytes().is_empty());

        // Overflow past capacity: startup DECSET sequences are evicted and tracked.
        push_mux_scrollback(&mut scrollback, &mut evicted, &[b'x'; 128], 128);
        assert_eq!(
            evicted.prefix_bytes(),
            b"\x1b[?1049h\x1b[?1002h\x1b[?1006h\x1b[?2004h"
        );

        // Disabling alternate scroll (?1007l) is also preserved when evicted.
        push_mux_scrollback(&mut scrollback, &mut evicted, b"\x1b[?1007l", 128);
        push_mux_scrollback(&mut scrollback, &mut evicted, &[b'y'; 128], 128);
        assert_eq!(
            evicted.prefix_bytes(),
            b"\x1b[?1049h\x1b[?1002h\x1b[?1006h\x1b[?1007l\x1b[?2004h"
        );

        // Clean exit (DECRST) or full reset (RIS) clears evicted modes back to defaults.
        push_mux_scrollback(
            &mut scrollback,
            &mut evicted,
            b"\x1b[?1006l\x1b[?1002l\x1b[?1049l\x1b[?2004l\x1b[?1007h",
            128,
        );
        push_mux_scrollback(&mut scrollback, &mut evicted, &[b'z'; 128], 128);
        assert!(evicted.prefix_bytes().is_empty());

        // RIS (\x1bc) resets all active modes at once.
        push_mux_scrollback(&mut scrollback, &mut evicted, b"\x1b[?1049h\x1b[?1000h\x1bc", 8);
        push_mux_scrollback(&mut scrollback, &mut evicted, &[b'a'; 8], 8);
        assert!(evicted.prefix_bytes().is_empty());
    }

    #[test]
    fn mux_scrollback_tracks_resize_timeline_across_eviction_and_dec_prefix() {
        let mut sb = MuxScrollback::new((129, 45));
        // Resizes before any bytes simply update start_size without emitting checkpoints.
        sb.record_resize((120, 40));
        assert_eq!(sb.snapshot().initial_size, (120, 40));
        assert!(sb.snapshot().resizes.is_empty());

        sb.push(b"\x1b[?1049hhello", 32);
        // Consecutive resizes with no bytes between coalesce to the latest size.
        sb.record_resize((100, 30));
        sb.record_resize((81, 27));
        sb.push(b"world", 32);

        let snap = sb.snapshot();
        assert_eq!(snap.initial_size, (120, 40));
        assert_eq!(snap.current_size, (81, 27));
        assert_eq!(snap.resizes, vec![(b"\x1b[?1049hhello".len(), 81, 27)]);

        // Evict the leading DECSET + "hello", keeping only post-resize bytes + a second resize.
        sb.push(&[b'x'; 27], 32);
        let snap2 = sb.snapshot();
        // `\x1b[?1049h` (8 bytes) was evicted -> prefix is `\x1b[?1049h` (8 bytes).
        assert!(snap2.bytes.starts_with(b"\x1b[?1049h"));
        // Checkpoint at offset 13 is now past start_offset (13 > 13? Wait: total written = 13 + 5 + 27 = 45, limit 32 -> start_offset = 13).
        // Because start_offset == 13 == checkpoint offset, start_size advanced to (81, 27) and resizes is empty!
        assert_eq!(snap2.initial_size, (81, 27));
        assert_eq!(snap2.current_size, (81, 27));
        assert!(snap2.resizes.is_empty());

        // A resize after eviction shifts its reported offset by the evicted DEC prefix length.
        sb.record_resize((90, 30));
        sb.push(b"ok", 32);
        let snap3 = sb.snapshot();
        let prefix_len = b"\x1b[?1049h".len();
        assert_eq!(snap3.initial_size, (81, 27));
        assert_eq!(snap3.current_size, (90, 30));
        assert_eq!(snap3.resizes, vec![(prefix_len + 30, 90, 30)]);
    }

    #[test]
    fn windows_cmdline_and_env_block_formatting() {
        assert_eq!(build_windows_cmdline(None), "powershell.exe");
        assert_eq!(
            build_windows_cmdline(Some("echo hello world")),
            "powershell.exe -NoProfile -Command \"echo hello world\""
        );
        assert_eq!(
            build_windows_cmdline(Some(r#"echo "a b" C:\Program Files\"#)),
            r#"powershell.exe -NoProfile -Command "echo \"a b\" C:\Program Files\\""#
        );
        assert_eq!(escape_windows_arg(""), "\"\"");
        assert_eq!(escape_windows_arg("simple"), "simple");

        let base = vec![
            (std::ffi::OsString::from("Path"), std::ffi::OsString::from(r"C:\Windows")),
            (std::ffi::OsString::from("term"), std::ffi::OsString::from("dumb")),
            (std::ffi::OsString::from("CODEX_HOME"), std::ffi::OsString::from(r"C:\isolated")),
            (std::ffi::OsString::from("CLAUDE_CONFIG_DIR"), std::ffi::OsString::from(r"C:\isolated-claude")),
            (std::ffi::OsString::from("XDG_ACTIVATION_TOKEN"), std::ffi::OsString::from("drop-me")),
        ];
        let restored = vec![
            ("CODEX_HOME", Some(std::ffi::OsString::from(r"C:\Users\me\.codex"))),
            ("CLAUDE_CONFIG_DIR", None),
        ];
        let entries = build_windows_env_entries(
            base,
            &restored,
            &[("CODEANY_PANE_ID", "pane-1")],
        );
        let pairs: Vec<(String, String)> = entries
            .into_iter()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("CODEANY_PANE_ID".into(), "pane-1".into()),
                ("CODEX_HOME".into(), r"C:\Users\me\.codex".into()),
                ("COLORTERM".into(), "truecolor".into()),
                ("Path".into(), r"C:\Windows".into()),
                ("TERM".into(), "xterm-256color".into()),
                ("TERM_PROGRAM".into(), "codeany".into()),
            ]
        );
    }
}

#[cfg(all(test, windows))]
mod windows_pty_tests {
    use super::*;

    async fn read_until<S>(ws: &mut S, needle: &str) -> String
    where
        S: futures::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    {
        let mut seen = String::new();
        while !seen.contains(needle) {
            match ws.next().await {
                Some(Ok(Message::Binary(bytes))) => seen.push_str(&String::from_utf8_lossy(&bytes)),
                Some(Ok(Message::Text(text))) => seen.push_str(&text),
                other => panic!("the Windows shell stopped before `{needle}`: {other:?}\n{seen}"),
            }
        }
        seen
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn windows_shell_opens_runs_command_resizes_and_exits() {
        let dir = std::env::temp_dir();
        let url = server_url().await.unwrap();
        let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
        let open = json!({
            "open": {
                "cwd": dir,
                "cols": 100,
                "rows": 30,
                "command": "Write-Output ('pty-' + (40+2))"
            }
        });
        ws.send(Message::Text(open.to_string().into())).await.unwrap();
        let flow = async {
            assert!(read_until(&mut ws, r#""ok":true"#).await.contains(r#""command":true"#));
            let out = read_until(&mut ws, "pty-42").await;
            assert!(out.contains("pty-42"), "{out}");
            let exit = read_until(&mut ws, r#""exit":true"#).await;
            assert!(exit.contains(r#""success":true"#), "{exit}");
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), flow)
            .await
            .expect("Windows ConPTY one-shot command completed in time");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn windows_mux_session_attach_send_read_and_kill() {
        let dir = std::env::temp_dir();
        let session_id = format!("test-win-mux-{}", uuid::Uuid::new_v4().simple());
        let url = server_url().await.unwrap();
        let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap();
        let attach = json!({
            "attach": {
                "id": session_id,
                "cwd": dir,
                "cols": 100,
                "rows": 30
            }
        });
        ws.send(Message::Text(attach.to_string().into())).await.unwrap();
        let flow = async {
            assert!(read_until(&mut ws, r#""ok":true"#).await.contains(r#""ok":true"#));
            ws.send(Message::Text(json!({ "resize": { "cols": 90, "rows": 25 } }).to_string().into()))
                .await
                .unwrap();
            send_mux_input(&session_id, "Write-Output ('winmux-' + (20+22))", true).unwrap();
            read_until(&mut ws, "winmux-42").await;
            let (text, meta) = read_mux_output(&session_id, 80, false).unwrap();
            assert!(text.contains("winmux-42"), "{text}");
            assert_eq!(meta.id, session_id);
            let _ = ws.close(None).await;
        };
        let res = tokio::time::timeout(std::time::Duration::from_secs(30), flow).await;
        assert!(kill_mux_session(&session_id));
        res.expect("Windows mux session completed in time");
    }
}
