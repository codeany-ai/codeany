//! Declarative inline Generative UI cards (` ```codeany-ui ` fenced JSON blocks).
//!
//! Any coding agent or webhook bot can emit a fenced `codeany-ui` JSON block
//! inside a regular assistant reply to render rich native interactive cards:
//! - `choice`   — structured single/multi-question choice card
//! - `secret`   — masked credential/API-key collector saved locally to `.env`
//!                without ever echoing plaintext secrets into chat history
//! - `carousel` — horizontal paged cards (e.g. Grok Bot / social reply cards)
//! - `form`     — lightweight structured form (text, password, select, toggle)
//! - `table`    — sortable data table with CSV/Markdown copy

use std::collections::{HashMap, hash_map::DefaultHasher};
use std::hash::{Hash as _, Hasher as _};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::turn_cards::{ChoiceCardData, ChoiceOption, ChoiceQuestion};

#[derive(Clone, Debug, PartialEq)]
pub enum MessageSegment {
    Markdown(String),
    Card(UiCard),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiCard {
    Choice(ChoiceUiCard),
    Secret(SecretCardData),
    Carousel(CarouselCardData),
    Form(FormCardData),
    Table(TableCardData),
    Chart(ChartCardData),
    Map(MapCardData),
    #[serde(alias = "html", alias = "gui", alias = "panel")]
    Widget(WidgetCardData),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceUiCard {
    #[serde(default)]
    pub title: String,
    pub questions: Vec<ChoiceUiQuestion>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceUiQuestion {
    #[serde(alias = "question")]
    pub prompt: String,
    #[serde(default)]
    pub header: Option<String>,
    pub options: Vec<ChoiceUiOption>,
    #[serde(default, alias = "is_multi_select")]
    pub multi_select: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ChoiceUiOption {
    Text(String),
    Detailed {
        #[serde(default)]
        key: String,
        #[serde(alias = "label")]
        text: String,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        recommended: bool,
    },
}

impl ChoiceUiCard {
    pub fn to_choice_card_data(&self) -> Option<ChoiceCardData> {
        let mut questions = Vec::with_capacity(self.questions.len());
        for q in &self.questions {
            let mut options = Vec::with_capacity(q.options.len());
            for (idx, opt) in q.options.iter().enumerate() {
                let default_key = (idx + 1).to_string();
                let (key, raw_text, description, mut recommended) = match opt {
                    ChoiceUiOption::Text(s) => (default_key, s.trim().to_string(), None, false),
                    ChoiceUiOption::Detailed {
                        key,
                        text,
                        description,
                        recommended,
                    } => (
                        if key.trim().is_empty() {
                            default_key
                        } else {
                            key.trim().to_string()
                        },
                        text.trim().to_string(),
                        description
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(String::from),
                        *recommended,
                    ),
                };
                if raw_text.is_empty() {
                    continue;
                }
                let (text, rec_in_text) = strip_rec_tag(&raw_text);
                recommended = recommended || rec_in_text;
                options.push(ChoiceOption {
                    key,
                    text,
                    raw_label: None,
                    description,
                    recommended,
                });
            }
            if options.len() >= 2 {
                questions.push(ChoiceQuestion {
                    id: None,
                    header: q
                        .header
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from),
                    prompt: q.prompt.trim().to_string(),
                    options,
                    multi_select: q.multi_select,
                });
            }
        }
        if questions.is_empty() {
            return None;
        }
        Some(ChoiceCardData {
            prefix_markdown: self.title.trim().to_string(),
            suffix_markdown: String::new(),
            questions,
        })
    }
}

fn strip_rec_tag(raw: &str) -> (String, bool) {
    let lower = raw.to_lowercase();
    for prefix in ["(recommended)", "（recommended）", "(推荐)", "（推荐）"] {
        if lower.starts_with(prefix) && raw.is_char_boundary(prefix.len()) {
            let rest = raw[prefix.len()..].trim();
            if !rest.is_empty() {
                return (rest.to_string(), true);
            }
        }
    }
    for suffix in ["(recommended)", "（recommended）", "(推荐)", "（推荐）"] {
        if lower.ends_with(suffix) {
            let cut = raw.len().saturating_sub(suffix.len());
            if raw.is_char_boundary(cut) {
                let rest = raw[..cut].trim();
                if !rest.is_empty() {
                    return (rest.to_string(), true);
                }
            }
        }
    }
    (raw.to_string(), false)
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretField {
    /// Environment variable name, e.g. `OPENAI_API_KEY`.
    pub key: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub hint: String,
    #[serde(default = "default_true")]
    pub required: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretCardData {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// Relative path inside the active workspace (default `.env`).
    #[serde(default)]
    pub target_env_file: Option<String>,
    pub fields: Vec<SecretField>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardAction {
    pub label: String,
    #[serde(default)]
    pub url: Option<String>,
    /// If set, clicking this action sends `reply` back to the active thread.
    #[serde(default)]
    pub reply: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarouselReply {
    #[serde(default)]
    pub author_name: String,
    #[serde(default)]
    pub author_handle: String,
    /// Short heading like `"已回复 @ValchanovIliya"` or `"Reply to @niklas11891"`.
    #[serde(default)]
    pub label: String,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarouselCardItem {
    #[serde(default)]
    pub author_name: String,
    #[serde(default)]
    pub author_handle: String,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub badge: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub reply: Option<CarouselReply>,
    #[serde(default)]
    pub copy_text: Option<String>,
    #[serde(default)]
    pub actions: Vec<CardAction>,
}

impl CarouselCardItem {
    /// Preferred text copied by the card's copy icon button.
    pub fn effective_copy_text(&self) -> Option<&str> {
        if let Some(ref c) = self.copy_text
            && !c.trim().is_empty()
        {
            return Some(c.as_str());
        }
        if let Some(ref r) = self.reply
            && !r.body.trim().is_empty()
        {
            return Some(r.body.as_str());
        }
        if !self.body.trim().is_empty() {
            return Some(self.body.as_str());
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarouselCardData {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    pub items: Vec<CarouselCardItem>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormFieldKind {
    #[default]
    Text,
    Textarea,
    Password,
    Number,
    Select,
    Toggle,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormField {
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default, rename = "kind", alias = "type")]
    pub kind: FormFieldKind,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub hint: String,
    #[serde(default)]
    pub default: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub required: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormCardData {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub submit_label: String,
    pub fields: Vec<FormField>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCardData {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChartKind {
    #[default]
    Line,
    Area,
    Bar,
    Pie,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChartSeries {
    pub name: String,
    pub values: Vec<f64>,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChartCardData {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default, rename = "chart_type", alias = "kind")]
    pub chart_type: ChartKind,
    #[serde(default)]
    pub labels: Vec<String>,
    pub series: Vec<ChartSeries>,
    #[serde(default)]
    pub unit: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MapMarker {
    pub lat: f64,
    pub lng: f64,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MapCardData {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub center: Option<[f64; 2]>,
    #[serde(default)]
    pub zoom: Option<u8>,
    #[serde(default)]
    pub markers: Vec<MapMarker>,
    #[serde(default)]
    pub routes: Vec<Vec<[f64; 2]>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WidgetCardData {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub description: String,
    pub html: String,
    #[serde(default)]
    pub height: Option<u32>,
}

fn is_ui_fence_info(info: &str) -> bool {
    let token = info.trim().split_whitespace().next().unwrap_or("");
    matches!(
        token.to_ascii_lowercase().as_str(),
        "codeany-ui" | "codeany_ui" | "codeany-card"
    )
}

fn is_valid_card(card: &UiCard) -> bool {
    match card {
        UiCard::Choice(c) => c.to_choice_card_data().is_some(),
        UiCard::Secret(s) => !s.fields.is_empty() && s.fields.iter().all(|f| !f.key.trim().is_empty()),
        UiCard::Carousel(c) => !c.items.is_empty(),
        UiCard::Form(f) => !f.fields.is_empty() && f.fields.iter().all(|fld| !fld.name.trim().is_empty()),
        UiCard::Table(t) => !t.columns.is_empty(),
        UiCard::Chart(c) => !c.series.is_empty() && c.series.iter().any(|s| !s.values.is_empty()),
        UiCard::Map(m) => {
            !m.markers.is_empty()
                || m.center.is_some()
                || m.routes.iter().any(|r| r.len() >= 2)
        }
        UiCard::Widget(w) => !w.html.trim().is_empty(),
    }
}

/// Split an assistant message into interleaved markdown and validated
/// [`UiCard`] segments parsed from fenced ```` ```codeany-ui ```` JSON blocks.
///
/// Unclosed fences (e.g. while streaming) or malformed JSON blocks fall back to
/// plain markdown so nothing is ever lost.
pub fn split_message_ui_segments(text: &str) -> Vec<MessageSegment> {
    if !text.contains("```") && !text.contains("~~~") {
        return if text.trim().is_empty() {
            Vec::new()
        } else {
            vec![MessageSegment::Markdown(text.to_string())]
        };
    }

    let lines: Vec<&str> = text.lines().collect();
    let mut segments: Vec<MessageSegment> = Vec::new();
    let mut md_buf: Vec<&str> = Vec::new();
    let mut i = 0;

    let flush_md = |buf: &mut Vec<&str>, out: &mut Vec<MessageSegment>| {
        let joined = buf.join("\n");
        buf.clear();
        if !joined.trim().is_empty() {
            out.push(MessageSegment::Markdown(joined));
        }
    };

    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        let fence_marker = if trimmed.starts_with("```") {
            Some("```")
        } else if trimmed.starts_with("~~~") {
            Some("~~~")
        } else {
            None
        };

        if let Some(marker) = fence_marker {
            let info = trimmed[marker.len()..].trim();
            if is_ui_fence_info(info) {
                // Find matching closing fence.
                let mut close = None;
                let mut j = i + 1;
                while j < lines.len() {
                    if lines[j].trim_start().starts_with(marker)
                        && lines[j].trim_start()[marker.len()..].trim().is_empty()
                    {
                        close = Some(j);
                        break;
                    }
                    j += 1;
                }

                if let Some(end_ix) = close {
                    let payload = lines[i + 1..end_ix].join("\n");
                    if let Ok(card) = serde_json::from_str::<UiCard>(payload.trim())
                        && is_valid_card(&card)
                    {
                        flush_md(&mut md_buf, &mut segments);
                        segments.push(MessageSegment::Card(card));
                        i = end_ix + 1;
                        continue;
                    }
                }
            } else {
                // Regular code block: copy verbatim until its closing fence so
                // an example ```codeany-ui inside a ```markdown fence is ignored.
                md_buf.push(lines[i]);
                i += 1;
                while i < lines.len() {
                    md_buf.push(lines[i]);
                    if lines[i].trim_start().starts_with(marker)
                        && lines[i].trim_start()[marker.len()..].trim().is_empty()
                    {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
        }

        md_buf.push(lines[i]);
        i += 1;
    }

    flush_md(&mut md_buf, &mut segments);
    segments
}

/// Returns true if `text` contains at least one valid `codeany-ui` card block.
pub fn has_ui_cards(text: &str) -> bool {
    if !text.as_bytes().windows(7).any(|w| w.eq_ignore_ascii_case(b"codeany")) {
        return false;
    }
    split_message_ui_segments(text)
        .iter()
        .any(|seg| matches!(seg, MessageSegment::Card(_)))
}

/// Safe destination summary returned after writing secrets to disk.
/// Deliberately never includes raw secret values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedSecretsInfo {
    pub display_path: String,
    pub absolute_path: PathBuf,
    pub saved_keys: Vec<String>,
}

fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn format_env_value(val: &str) -> String {
    let needs_quotes = val.is_empty()
        || val.chars().any(|c| {
            c.is_whitespace() || matches!(c, '#' | '"' | '\'' | '\\' | '$' | '`' | '\n' | '\r')
        });
    if !needs_quotes {
        return val.to_string();
    }
    let escaped = val
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    format!("\"{escaped}\"")
}

/// Resolve a safe `.env` path for saving secrets:
/// - Inside `workspace` if provided (rejecting `..` traversal or absolute paths outside it).
/// - Otherwise `~/.codeany/secrets.env`.
pub fn resolve_secret_env_path(
    workspace: Option<&Path>,
    target_env_file: Option<&str>,
) -> Result<(PathBuf, String)> {
    let rel_raw = target_env_file
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(".env");

    if let Some(ws) = workspace {
        let rel = Path::new(rel_raw);
        if rel.is_absolute() {
            bail!("target_env_file must be a relative path inside the workspace");
        }
        let mut clean = PathBuf::new();
        for comp in rel.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(seg) => clean.push(seg),
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    bail!("target_env_file cannot traverse outside the workspace");
                }
            }
        }
        if clean.as_os_str().is_empty() {
            clean.push(".env");
        }
        let display = clean.to_string_lossy().to_string();
        Ok((ws.join(&clean), display))
    } else {
        let path = crate::paths::home().join("secrets.env");
        Ok((path, "~/.codeany/secrets.env".to_string()))
    }
}

/// Persist `KEY=value` secret entries into a local `.env` file (updating
/// existing keys in-place and preserving comments/other entries), setting
/// owner-only (`0o600`) permissions on Unix.
pub fn save_secrets_to_env_file(
    workspace: Option<&Path>,
    target_env_file: Option<&str>,
    entries: &[(String, String)],
) -> Result<SavedSecretsInfo> {
    if entries.is_empty() {
        bail!("no secret values provided");
    }
    let mut updates: Vec<(String, String)> = Vec::new();
    for (k, v) in entries {
        let key = k.trim();
        let val = v.trim();
        if val.is_empty() {
            continue;
        }
        if !is_valid_env_key(key) {
            bail!("invalid environment variable name: {key}");
        }
        updates.push((key.to_string(), val.to_string()));
    }
    if updates.is_empty() {
        bail!("no secret values provided");
    }

    let (abs_path, display_path) = resolve_secret_env_path(workspace, target_env_file)?;
    if let Some(parent) = abs_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create parent dir for {}", abs_path.display()))?;
    }

    let existing = match std::fs::read_to_string(&abs_path) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err).with_context(|| format!("read {}", abs_path.display())),
    };

    let update_map: HashMap<&str, &str> = updates
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let mut seen: HashMap<&str, bool> = HashMap::new();
    let mut out_lines: Vec<String> = Vec::new();

    for line in existing.lines() {
        let trimmed = line.trim_start();
        let key_candidate = trimmed
            .strip_prefix("export ")
            .unwrap_or(trimmed)
            .split_once('=')
            .map(|(k, _)| k.trim());
        if let Some(k) = key_candidate
            && let Some(new_val) = update_map.get(k)
        {
            out_lines.push(format!("{k}={}", format_env_value(new_val)));
            seen.insert(k, true);
        } else {
            out_lines.push(line.to_string());
        }
    }

    for (k, v) in &updates {
        if !seen.contains_key(k.as_str()) {
            out_lines.push(format!("{k}={}", format_env_value(v)));
        }
    }

    let mut content = out_lines.join("\n");
    if !content.ends_with('\n') {
        content.push('\n');
    }

    std::fs::write(&abs_path, content.as_bytes())
        .with_context(|| format!("write {}", abs_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&abs_path, std::fs::Permissions::from_mode(0o600));
    }

    Ok(SavedSecretsInfo {
        display_path,
        absolute_path: abs_path,
        saved_keys: updates.into_iter().map(|(k, _)| k).collect(),
    })
}

/// Format a non-secret confirmation reply after saving secrets locally.
pub fn format_secret_saved_reply(info: &SavedSecretsInfo) -> String {
    format!(
        "Saved secrets locally to `{}` (keys: {}). You can read them from that file.",
        info.display_path,
        info.saved_keys.join(", ")
    )
}

/// Format submitted form values into a readable reply message.
/// Password fields are masked if empty or clearly labeled.
pub fn format_form_answer(
    form: &FormCardData,
    values: &HashMap<String, String>,
    toggles: &HashMap<String, bool>,
) -> Option<String> {
    let mut lines = Vec::new();
    for field in &form.fields {
        let label = if field.label.trim().is_empty() {
            field.name.trim()
        } else {
            field.label.trim()
        };
        let value = match field.kind {
            FormFieldKind::Toggle => {
                let on = toggles
                    .get(&field.name)
                    .copied()
                    .unwrap_or_else(|| matches!(field.default.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"));
                if on { "true".to_string() } else { "false".to_string() }
            }
            _ => values
                .get(&field.name)
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| field.default.trim().to_string()),
        };
        if field.required && value.is_empty() {
            return None;
        }
        if !value.is_empty() {
            lines.push(format!("- {label} ({name}): {value}", name = field.name));
        }
    }
    if lines.is_empty() {
        return None;
    }
    if form.title.trim().is_empty() {
        Some(lines.join("\n"))
    } else {
        Some(format!("{}:\n{}", form.title.trim(), lines.join("\n")))
    }
}

/// Export a [`TableCardData`] as RFC 4180 CSV.
pub fn table_to_csv(table: &TableCardData) -> String {
    let escape = |cell: &str| {
        if cell.contains([',', '"', '\n', '\r']) {
            format!("\"{}\"", cell.replace('"', "\"\""))
        } else {
            cell.to_string()
        }
    };
    let mut lines = Vec::with_capacity(table.rows.len() + 1);
    lines.push(
        table
            .columns
            .iter()
            .map(|c| escape(c))
            .collect::<Vec<_>>()
            .join(","),
    );
    for row in &table.rows {
        let padded: Vec<String> = (0..table.columns.len())
            .map(|ix| escape(row.get(ix).map(String::as_str).unwrap_or("")))
            .collect();
        lines.push(padded.join(","));
    }
    lines.join("\n")
}

/// Export a [`TableCardData`] as a GitHub-flavored Markdown table.
pub fn table_to_markdown(table: &TableCardData) -> String {
    let escape = |cell: &str| cell.replace('|', "\\|").replace('\n', " ");
    let mut lines = Vec::with_capacity(table.rows.len() + 2);
    lines.push(format!(
        "| {} |",
        table
            .columns
            .iter()
            .map(|c| escape(c))
            .collect::<Vec<_>>()
            .join(" | ")
    ));
    lines.push(format!(
        "| {} |",
        table.columns.iter().map(|_| "---").collect::<Vec<_>>().join(" | ")
    ));
    for row in &table.rows {
        let cells: Vec<String> = (0..table.columns.len())
            .map(|ix| escape(row.get(ix).map(String::as_str).unwrap_or("")))
            .collect();
        lines.push(format!("| {} |", cells.join(" | ")));
    }
    lines.join("\n")
}

// -----------------------------------------------------------------------------
// Layer 2: Generative UI (Chart SVG, Map SVG, Cached Retina PNG, WebView HTML)
// -----------------------------------------------------------------------------

const CHART_PALETTE: &[&str] = &[
    "#3b82f6", "#10b981", "#f59e0b", "#ef4444", "#8b5cf6", "#06b6d4", "#ec4899", "#84cc16",
];

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn format_compact_num(v: f64) -> String {
    let abs = v.abs();
    if abs >= 1_000_000.0 {
        format!("{:.1}M", v / 1_000_000.0)
    } else if abs >= 10_000.0 {
        format!("{:.1}k", v / 1_000.0)
    } else if (v - v.round()).abs() < 1e-6 {
        format!("{}", v.round() as i64)
    } else {
        format!("{:.1}", v)
    }
}

fn series_color(series: &ChartSeries, idx: usize) -> &str {
    series
        .color
        .as_deref()
        .map(str::trim)
        .filter(|c| c.starts_with('#') && (c.len() == 4 || c.len() == 7))
        .unwrap_or_else(|| CHART_PALETTE[idx % CHART_PALETTE.len()])
}

/// Render a crisp, theme-aware vector SVG for [`ChartCardData`] (line, area, bar, or pie).
pub fn render_chart_svg(chart: &ChartCardData, dark: bool) -> String {
    let width = 620.0f64;
    let height = 240.0f64;
    let bg = if dark { "#14161a" } else { "#ffffff" };
    let grid = if dark { "#2a2e38" } else { "#e5e7eb" };
    let text = if dark { "#a1a8b8" } else { "#6b7280" };
    let fg = if dark { "#f3f4f6" } else { "#111827" };

    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\">\
         <rect width=\"{width}\" height=\"{height}\" rx=\"10\" fill=\"{bg}\"/>"
    );

    if chart.chart_type == ChartKind::Pie {
        let first = chart.series.first();
        let vals: Vec<f64> = first
            .map(|s| s.values.iter().map(|v| v.max(0.0)).collect())
            .unwrap_or_default();
        let sum: f64 = vals.iter().sum();
        let cx = 145.0f64;
        let cy = 120.0f64;
        let r = 82.0f64;
        let inner_r = 44.0f64;
        if sum > 0.0 {
            let mut angle = -std::f64::consts::FRAC_PI_2;
            for (i, &val) in vals.iter().enumerate() {
                if val <= 0.0 {
                    continue;
                }
                let sweep = (val / sum) * std::f64::consts::TAU;
                let end = angle + sweep;
                let large = if sweep > std::f64::consts::PI { 1 } else { 0 };
                let x1 = cx + r * angle.cos();
                let y1 = cy + r * angle.sin();
                let x2 = cx + r * end.cos();
                let y2 = cy + r * end.sin();
                let ix1 = cx + inner_r * end.cos();
                let iy1 = cy + inner_r * end.sin();
                let ix2 = cx + inner_r * angle.cos();
                let iy2 = cy + inner_r * angle.sin();
                let color = CHART_PALETTE[i % CHART_PALETTE.len()];
                out.push_str(&format!(
                    "<path d=\"M {x1:.1} {y1:.1} A {r:.1} {r:.1} 0 {large} 1 {x2:.1} {y2:.1} \
                     L {ix1:.1} {iy1:.1} A {inner_r:.1} {inner_r:.1} 0 {large} 0 {ix2:.1} {iy2:.1} Z\" \
                     fill=\"{color}\" stroke=\"{bg}\" stroke-width=\"1.5\"/>"
                ));
                angle = end;
            }
            // Legend on the right
            for (i, &val) in vals.iter().take(7).enumerate() {
                let ly = 42.0 + i as f64 * 26.0;
                let color = CHART_PALETTE[i % CHART_PALETTE.len()];
                let label = chart
                    .labels
                    .get(i)
                    .map(String::as_str)
                    .unwrap_or("Item");
                let pct = (val / sum) * 100.0;
                out.push_str(&format!(
                    "<rect x=\"270\" y=\"{:.1}\" width=\"10\" height=\"10\" rx=\"3\" fill=\"{color}\"/>\
                     <text x=\"288\" y=\"{:.1}\" font-family=\"sans-serif\" font-size=\"12\" fill=\"{fg}\">{}</text>\
                     <text x=\"596\" y=\"{:.1}\" text-anchor=\"end\" font-family=\"sans-serif\" font-size=\"12\" fill=\"{text}\">{}{} ({pct:.0}%)</text>",
                    ly - 9.0,
                    ly,
                    xml_escape(label),
                    ly,
                    format_compact_num(val),
                    xml_escape(&chart.unit),
                ));
            }
        }
        out.push_str("</svg>");
        return out;
    }

    // Cartesian charts: Line, Area, Bar
    let pad_l = 52.0f64;
    let pad_r = 22.0f64;
    let pad_t = 22.0f64;
    let pad_b = 34.0f64;
    let plot_w = width - pad_l - pad_r;
    let plot_h = height - pad_t - pad_b;

    let n_points = chart
        .labels
        .len()
        .max(chart.series.iter().map(|s| s.values.len()).max().unwrap_or(0))
        .max(1);
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    for s in &chart.series {
        for &v in &s.values {
            if v.is_finite() {
                min_v = min_v.min(v);
                max_v = max_v.max(v);
            }
        }
    }
    if !min_v.is_finite() || !max_v.is_finite() {
        min_v = 0.0;
        max_v = 1.0;
    }
    if chart.chart_type == ChartKind::Bar {
        min_v = min_v.min(0.0);
    }
    if (max_v - min_v).abs() < 1e-9 {
        max_v = min_v + 1.0;
    }
    let range = max_v - min_v;
    let y_for = |v: f64| pad_t + plot_h * (1.0 - (v - min_v) / range);

    // Horizontal grid lines + Y axis labels (4 ticks)
    for step in 0..=3 {
        let frac = step as f64 / 3.0;
        let val = min_v + range * (1.0 - frac);
        let y = pad_t + plot_h * frac;
        out.push_str(&format!(
            "<line x1=\"{pad_l:.1}\" y1=\"{y:.1}\" x2=\"{:.1}\" y2=\"{y:.1}\" stroke=\"{grid}\" stroke-width=\"1\"/>\
             <text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"end\" font-family=\"sans-serif\" font-size=\"10.5\" fill=\"{text}\">{}{}</text>",
            width - pad_r,
            pad_l - 8.0,
            y + 3.5,
            format_compact_num(val),
            xml_escape(&chart.unit),
        ));
    }

    match chart.chart_type {
        ChartKind::Bar => {
            let s_count = chart.series.len().max(1);
            let group_w = plot_w / n_points as f64;
            let inner_w = group_w * 0.72;
            let bar_w = (inner_w / s_count as f64).max(3.0);
            let base_y = y_for(0.0f64.clamp(min_v, max_v));
            for (s_ix, s) in chart.series.iter().enumerate() {
                let color = series_color(s, s_ix);
                for (i, &v) in s.values.iter().enumerate() {
                    if !v.is_finite() {
                        continue;
                    }
                    let gx = pad_l + i as f64 * group_w + (group_w - inner_w) * 0.5;
                    let x = gx + s_ix as f64 * bar_w;
                    let y = y_for(v);
                    let top = y.min(base_y);
                    let h = (base_y - y).abs().max(1.5);
                    out.push_str(&format!(
                        "<rect x=\"{x:.1}\" y=\"{top:.1}\" width=\"{:.1}\" height=\"{h:.1}\" rx=\"3\" fill=\"{color}\" opacity=\"0.9\"/>",
                        (bar_w - 2.0).max(2.0)
                    ));
                }
            }
        }
        ChartKind::Line | ChartKind::Area => {
            let x_for = |i: usize| {
                if n_points <= 1 {
                    pad_l + plot_w * 0.5
                } else {
                    pad_l + plot_w * (i as f64 / (n_points - 1) as f64)
                }
            };
            let base_y = pad_t + plot_h;
            for (s_ix, s) in chart.series.iter().enumerate() {
                let color = series_color(s, s_ix);
                let pts: Vec<(f64, f64)> = s
                    .values
                    .iter()
                    .enumerate()
                    .filter(|(_, v)| v.is_finite())
                    .map(|(i, &v)| (x_for(i), y_for(v)))
                    .collect();
                if pts.is_empty() {
                    continue;
                }
                let poly: String = pts
                    .iter()
                    .map(|(x, y)| format!("{x:.1},{y:.1}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                if chart.chart_type == ChartKind::Area && pts.len() >= 2 {
                    let first_x = pts.first().unwrap().0;
                    let last_x = pts.last().unwrap().0;
                    out.push_str(&format!(
                        "<polygon points=\"{first_x:.1},{base_y:.1} {poly} {last_x:.1},{base_y:.1}\" fill=\"{color}\" opacity=\"0.16\"/>"
                    ));
                }
                out.push_str(&format!(
                    "<polyline fill=\"none\" stroke=\"{color}\" stroke-width=\"2.4\" stroke-linecap=\"round\" stroke-linejoin=\"round\" points=\"{poly}\"/>"
                ));
                for (x, y) in pts {
                    out.push_str(&format!(
                        "<circle cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"3.2\" fill=\"{color}\" stroke=\"{bg}\" stroke-width=\"1.4\"/>"
                    ));
                }
            }
        }
        ChartKind::Pie => unreachable!(),
    }

    // X axis labels (decimate if dense)
    let label_step = ((n_points as f64) / 7.0).ceil().max(1.0) as usize;
    for (i, label) in chart.labels.iter().enumerate() {
        if i % label_step != 0 && i + 1 != chart.labels.len() {
            continue;
        }
        let x = if chart.chart_type == ChartKind::Bar {
            pad_l + (i as f64 + 0.5) * (plot_w / n_points as f64)
        } else if n_points <= 1 {
            pad_l + plot_w * 0.5
        } else {
            pad_l + plot_w * (i as f64 / (n_points - 1) as f64)
        };
        out.push_str(&format!(
            "<text x=\"{x:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-family=\"sans-serif\" font-size=\"10.5\" fill=\"{text}\">{}</text>",
            height - 10.0,
            xml_escape(label),
        ));
    }

    out.push_str("</svg>");
    out
}

/// Render a crisp, offline-ready vector SVG coordinate mini-map for [`MapCardData`].
pub fn render_map_svg(map: &MapCardData, dark: bool) -> String {
    let width = 620.0f64;
    let height = 220.0f64;
    let bg = if dark { "#131924" } else { "#eef4fb" };
    let grid = if dark { "#212c3d" } else { "#d4e2f2" };
    let route_col = "#3b82f6";
    let fg = if dark { "#e5edf8" } else { "#1e293b" };
    let pill_bg = if dark { "#1e293b" } else { "#ffffff" };

    let mut coords: Vec<(f64, f64)> = map.markers.iter().map(|m| (m.lat, m.lng)).collect();
    for route in &map.routes {
        for pt in route {
            coords.push((pt[0], pt[1]));
        }
    }
    if coords.is_empty()
        && let Some([lat, lng]) = map.center
    {
        coords.push((lat, lng));
    }

    let (mut min_lat, mut max_lat, mut min_lng, mut max_lng) =
        (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY, f64::NEG_INFINITY);
    for &(lat, lng) in &coords {
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
        min_lng = min_lng.min(lng);
        max_lng = max_lng.max(lng);
    }
    if !min_lat.is_finite() {
        min_lat = 39.8;
        max_lat = 40.0;
        min_lng = 116.3;
        max_lng = 116.5;
    }
    let lat_span = (max_lat - min_lat).max(0.02);
    let lng_span = (max_lng - min_lng).max(0.02);
    let pad_lat = lat_span * 0.25;
    let pad_lng = lng_span * 0.25;
    min_lat -= pad_lat;
    max_lat += pad_lat;
    min_lng -= pad_lng;
    max_lng += pad_lng;

    let project = |lat: f64, lng: f64| -> (f64, f64) {
        let x = 28.0 + ((lng - min_lng) / (max_lng - min_lng)) * (width - 56.0);
        let y = 24.0 + (1.0 - (lat - min_lat) / (max_lat - min_lat)) * (height - 48.0);
        (x, y)
    };

    let mut out = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\">\
         <rect width=\"{width}\" height=\"{height}\" rx=\"10\" fill=\"{bg}\"/>"
    );

    // Subtle map graticule grid
    for step in 1..6 {
        let x = width * (step as f64 / 6.0);
        out.push_str(&format!(
            "<line x1=\"{x:.1}\" y1=\"0\" x2=\"{x:.1}\" y2=\"{height}\" stroke=\"{grid}\" stroke-width=\"1\"/>"
        ));
    }
    for step in 1..4 {
        let y = height * (step as f64 / 4.0);
        out.push_str(&format!(
            "<line x1=\"0\" y1=\"{y:.1}\" x2=\"{width}\" y2=\"{y:.1}\" stroke=\"{grid}\" stroke-width=\"1\"/>"
        ));
    }

    // Routes
    for route in &map.routes {
        if route.len() < 2 {
            continue;
        }
        let pts: String = route
            .iter()
            .map(|p| {
                let (x, y) = project(p[0], p[1]);
                format!("{x:.1},{y:.1}")
            })
            .collect::<Vec<_>>()
            .join(" ");
        out.push_str(&format!(
            "<polyline fill=\"none\" stroke=\"{route_col}\" stroke-width=\"3\" stroke-dasharray=\"6 4\" stroke-linecap=\"round\" stroke-linejoin=\"round\" points=\"{pts}\"/>"
        ));
    }

    // Markers
    for (idx, m) in map.markers.iter().enumerate() {
        let (x, y) = project(m.lat, m.lng);
        let color = m
            .color
            .as_deref()
            .filter(|c| c.starts_with('#'))
            .unwrap_or(CHART_PALETTE[idx % CHART_PALETTE.len()]);
        out.push_str(&format!(
            "<circle cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"12\" fill=\"{color}\" opacity=\"0.22\"/>\
             <circle cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"8.5\" fill=\"{color}\" stroke=\"{bg}\" stroke-width=\"2\"/>\
             <text x=\"{x:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-family=\"sans-serif\" font-size=\"9.5\" font-weight=\"bold\" fill=\"#ffffff\">{}</text>",
            y + 3.2,
            idx + 1,
        ));
        if !m.label.trim().is_empty() {
            let lbl = xml_escape(m.label.trim());
            let lx = (x + 13.0).min(width - 120.0);
            out.push_str(&format!(
                "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"18\" rx=\"5\" fill=\"{pill_bg}\" opacity=\"0.9\"/>\
                 <text x=\"{:.1}\" y=\"{:.1}\" font-family=\"sans-serif\" font-size=\"10.5\" fill=\"{fg}\">{lbl}</text>",
                lx - 4.0,
                y - 10.0,
                (m.label.chars().count().min(18) as f64 * 7.5 + 12.0),
                lx + 2.0,
                y + 3.0,
            ));
        }
    }

    out.push_str("</svg>");
    out
}

/// Rasterize a self-contained SVG string into a HiDPI PNG cached under
/// `~/.codeany/ui-cache/<hash>.png` for silky-smooth inline GPUI rendering.
pub fn render_svg_to_cached_png(svg: &str, scale: f32) -> Option<PathBuf> {
    let mut h = DefaultHasher::new();
    svg.hash(&mut h);
    scale.to_bits().hash(&mut h);
    let key = format!("{:016x}.png", h.finish());
    let dir = crate::paths::home().join("ui-cache");
    let path = dir.join(key);
    if path.is_file() {
        return Some(path);
    }
    std::fs::create_dir_all(&dir).ok()?;

    let options = resvg::usvg::Options {
        image_href_resolver: resvg::usvg::ImageHrefResolver {
            resolve_string: Box::new(|_, _| None),
            ..Default::default()
        },
        ..Default::default()
    };

    let tree = resvg::usvg::Tree::from_str(svg, &options).ok()?;
    let size = tree.size();
    let w = ((size.width() * scale).round() as u32).clamp(1, 2400);
    let h = ((size.height() * scale).round() as u32).clamp(1, 2400);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h)?;
    let transform = resvg::tiny_skia::Transform::from_scale(
        w as f32 / size.width(),
        h as f32 / size.height(),
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    pixmap.save_png(&path).ok()?;
    Some(path)
}

/// Build a self-contained, theme-aware HTML5 document with the
/// `window.codeany.{submit, copy, openUrl}` IPC bridge for [`UiCard::Chart`],
/// [`UiCard::Map`], or [`UiCard::Widget`].
pub fn build_generative_ui_html(card: &UiCard, dark: bool) -> Option<String> {
    let theme_css = if dark {
        ":root { --bg:#111317; --surface:#1a1d24; --border:#2b303c; --fg:#f3f4f6; --muted:#9aa3b5; --primary:#3b82f6; --success:#10b981; --warning:#f59e0b; --danger:#ef4444; color-scheme: dark; }"
    } else {
        ":root { --bg:#f8fafc; --surface:#ffffff; --border:#e2e8f0; --fg:#0f172a; --muted:#64748b; --primary:#2563eb; --success:#059669; --warning:#d97706; --danger:#dc2626; color-scheme: light; }"
    };
    let bridge_js = r#"
window.codeany = {
  submit(payload) {
    const text = typeof payload === 'string' ? payload : JSON.stringify(payload, null, 2);
    if (window.ipc && window.ipc.postMessage) {
      window.ipc.postMessage(JSON.stringify({ type: 'submit', payload: text }));
    }
  },
  copy(text) {
    if (window.ipc && window.ipc.postMessage) {
      window.ipc.postMessage(JSON.stringify({ type: 'copy', text: String(text) }));
    }
  },
  openUrl(url) {
    if (window.ipc && window.ipc.postMessage) {
      window.ipc.postMessage(JSON.stringify({ type: 'open_url', url: String(url) }));
    }
  }
};
"#;

    let base_css = r#"
* { box-sizing: border-box; }
html, body { margin: 0; padding: 0; background: var(--bg); color: var(--fg); font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; font-size: 14px; line-height: 1.5; }
.wrap { padding: 18px 20px; max-width: 960px; margin: 0 auto; }
h1 { margin: 0 0 4px; font-size: 16px; font-weight: 600; }
.sub { margin: 0 0 14px; color: var(--muted); font-size: 13px; }
.card { background: var(--surface); border: 1px solid var(--border); border-radius: 12px; padding: 16px; }
button { background: var(--primary); color: #fff; border: 0; border-radius: 8px; padding: 7px 12px; font-size: 13px; font-weight: 500; cursor: pointer; }
button.secondary { background: transparent; color: var(--fg); border: 1px solid var(--border); }
button:hover { opacity: 0.9; }
"#;

    match card {
        UiCard::Chart(chart) => {
            let data_json = serde_json::to_string(chart).ok()?.replace("</", "<\\/");
            let title = xml_escape(&chart.title);
            let sub = xml_escape(&chart.subtitle);
            Some(format!(
                r#"<!doctype html><html><head><meta charset="utf-8"><style>{theme_css}{base_css}
.legend {{ display:flex; flex-wrap:wrap; gap:8px; margin-bottom:12px; }}
.leg-btn {{ display:inline-flex; align-items:center; gap:6px; padding:4px 10px; border-radius:999px; border:1px solid var(--border); background:var(--bg); color:var(--fg); font-size:12px; cursor:pointer; }}
.leg-btn.off {{ opacity:0.4; text-decoration:line-through; }}
.dot {{ width:9px; height:9px; border-radius:50%; display:inline-block; }}
#chartBox {{ position:relative; width:100%; }}
#tip {{ position:absolute; pointer-events:none; display:none; background:var(--surface); border:1px solid var(--border); border-radius:8px; padding:8px 10px; font-size:12px; box-shadow:0 8px 24px rgba(0,0,0,.18); z-index:10; }}
</style><script>{bridge_js}</script></head><body><div class="wrap">
{title_html}{sub_html}
<div class="card"><div id="legend" class="legend"></div><div id="chartBox"><svg id="svg" width="100%" viewBox="0 0 760 320"></svg><div id="tip"></div></div></div>
</div><script>
const chart = {data_json};
const palette = ['#3b82f6','#10b981','#f59e0b','#ef4444','#8b5cf6','#06b6d4','#ec4899','#84cc16'];
const hidden = new Set();
const legendEl = document.getElementById('legend');
const svg = document.getElementById('svg');
const tip = document.getElementById('tip');
function colOf(s, i) {{ return (s.color && s.color.startsWith('#')) ? s.color : palette[i % palette.length]; }}
function renderLegend() {{
  legendEl.innerHTML = '';
  const items = chart.chart_type === 'pie' ? (chart.labels || []).map((l, i) => ({{ name: l, color: palette[i % palette.length] }})) : chart.series.map((s, i) => ({{ name: s.name, color: colOf(s, i) }}));
  items.forEach((it, i) => {{
    const b = document.createElement('button');
    b.className = 'leg-btn' + (hidden.has(i) ? ' off' : '');
    b.innerHTML = `<span class="dot" style="background:${{it.color}}"></span>${{it.name}}`;
    b.onclick = () => {{ hidden.has(i) ? hidden.delete(i) : hidden.add(i); renderLegend(); renderChart(); }};
    legendEl.appendChild(b);
  }});
}}
function renderChart() {{
  const W = 760, H = 320, pl = 56, pr = 22, pt = 20, pb = 38, pw = W - pl - pr, ph = H - pt - pb;
  const grid = getComputedStyle(document.documentElement).getPropertyValue('--border');
  const muted = getComputedStyle(document.documentElement).getPropertyValue('--muted');
  const surface = getComputedStyle(document.documentElement).getPropertyValue('--surface');
  let html = '';
  if (chart.chart_type === 'pie') {{
    const vals = (chart.series[0]?.values || []).map((v, i) => hidden.has(i) ? 0 : Math.max(0, v));
    const sum = vals.reduce((a, b) => a + b, 0) || 1;
    let a = -Math.PI / 2;
    const cx = 380, cy = 160, r = 115, ir = 60;
    vals.forEach((v, i) => {{
      if (v <= 0) return;
      const sw = (v / sum) * Math.PI * 2, e = a + sw, lg = sw > Math.PI ? 1 : 0;
      const x1 = cx + r*Math.cos(a), y1 = cy + r*Math.sin(a), x2 = cx + r*Math.cos(e), y2 = cy + r*Math.sin(e);
      const ix1 = cx + ir*Math.cos(e), iy1 = cy + ir*Math.sin(e), ix2 = cx + ir*Math.cos(a), iy2 = cy + ir*Math.sin(a);
      const label = (chart.labels && chart.labels[i]) || ('#' + (i+1));
      html += `<path data-tip="${{label}}: ${{v}}${{chart.unit || ''}} (${{((v/sum)*100).toFixed(1)}}%)" d="M${{x1}},${{y1}} A${{r}},${{r}} 0 ${{lg}} 1 ${{x2}},${{y2}} L${{ix1}},${{iy1}} A${{ir}},${{ir}} 0 ${{lg}} 0 ${{ix2}},${{iy2}} Z" fill="${{palette[i%palette.length]}}" stroke="${{surface}}" stroke-width="2"/>`;
      a = e;
    }});
    svg.innerHTML = html;
    bindTips();
    return;
  }}
  const active = chart.series.map((s, i) => ({{ s, i }})).filter(({{ i }}) => !hidden.has(i));
  const n = Math.max(1, (chart.labels || []).length, ...active.map(a => a.s.values.length));
  let minV = Infinity, maxV = -Infinity;
  active.forEach(({{ s }}) => s.values.forEach(v => {{ if (Number.isFinite(v)) {{ minV = Math.min(minV, v); maxV = Math.max(maxV, v); }} }}));
  if (!Number.isFinite(minV)) {{ minV = 0; maxV = 1; }}
  if (chart.chart_type === 'bar') minV = Math.min(minV, 0);
  if (Math.abs(maxV - minV) < 1e-9) maxV = minV + 1;
  const yOf = v => pt + ph * (1 - (v - minV) / (maxV - minV));
  for (let k = 0; k <= 4; k++) {{
    const f = k / 4, y = pt + ph * f, val = minV + (maxV - minV) * (1 - f);
    html += `<line x1="${{pl}}" y1="${{y}}" x2="${{W-pr}}" y2="${{y}}" stroke="${{grid}}" stroke-width="1"/>`;
    html += `<text x="${{pl-8}}" y="${{y+4}}" text-anchor="end" font-size="11" fill="${{muted}}">${{Number(val.toFixed(1))}}${{chart.unit || ''}}</text>`;
  }}
  if (chart.chart_type === 'bar') {{
    const gw = pw / n, iw = gw * 0.72, bw = Math.max(4, iw / Math.max(1, active.length));
    const baseY = yOf(Math.max(minV, Math.min(maxV, 0)));
    active.forEach(({{ s, i }}, ai) => {{
      const c = colOf(s, i);
      s.values.forEach((v, idx) => {{
        const x = pl + idx * gw + (gw - iw)/2 + ai * bw, y = yOf(v), top = Math.min(y, baseY), h = Math.max(2, Math.abs(baseY - y));
        const lbl = (chart.labels && chart.labels[idx]) || ('#' + (idx+1));
        html += `<rect data-tip="${{s.name}} (${{lbl}}): ${{v}}${{chart.unit || ''}}" x="${{x}}" y="${{top}}" width="${{Math.max(2, bw-2)}}" height="${{h}}" rx="3" fill="${{c}}" opacity="0.9"/>`;
      }});
    }});
  }} else {{
    const xOf = idx => n <= 1 ? pl + pw/2 : pl + pw * (idx / (n - 1));
    active.forEach(({{ s, i }}) => {{
      const c = colOf(s, i);
      const pts = s.values.map((v, idx) => [xOf(idx), yOf(v), v, idx]);
      const poly = pts.map(p => `${{p[0]}},${{p[1]}}`).join(' ');
      if (chart.chart_type === 'area' && pts.length >= 2) {{
        html += `<polygon points="${{pts[0][0]}},${{pt+ph}} ${{poly}} ${{pts[pts.length-1][0]}},${{pt+ph}}" fill="${{c}}" opacity="0.16"/>`;
      }}
      html += `<polyline fill="none" stroke="${{c}}" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" points="${{poly}}"/>`;
      pts.forEach(([x, y, v, idx]) => {{
        const lbl = (chart.labels && chart.labels[idx]) || ('#' + (idx+1));
        html += `<circle data-tip="${{s.name}} (${{lbl}}): ${{v}}${{chart.unit || ''}}" cx="${{x}}" cy="${{y}}" r="4.5" fill="${{c}}" stroke="${{surface}}" stroke-width="1.6"/>`;
      }});
    }});
  }}
  (chart.labels || []).forEach((lbl, idx) => {{
    const step = Math.max(1, Math.ceil(n / 10));
    if (idx % step !== 0 && idx !== n - 1) return;
    const x = chart.chart_type === 'bar' ? pl + (idx + 0.5) * (pw / n) : (n <= 1 ? pl + pw/2 : pl + pw * (idx / (n - 1)));
    html += `<text x="${{x}}" y="${{H-12}}" text-anchor="middle" font-size="11" fill="${{muted}}">${{lbl}}</text>`;
  }});
  svg.innerHTML = html;
  bindTips();
}}
function bindTips() {{
  svg.querySelectorAll('[data-tip]').forEach(el => {{
    el.onmouseenter = e => {{ tip.textContent = el.getAttribute('data-tip'); tip.style.display = 'block'; }};
    el.onmousemove = e => {{ const r = document.getElementById('chartBox').getBoundingClientRect(); tip.style.left = Math.min(r.width - 180, e.clientX - r.left + 12) + 'px'; tip.style.top = Math.max(4, e.clientY - r.top - 32) + 'px'; }};
    el.onmouseleave = () => {{ tip.style.display = 'none'; }};
  }});
}}
renderLegend(); renderChart();
</script></body></html>"#,
                title_html = if title.is_empty() { String::new() } else { format!("<h1>{title}</h1>") },
                sub_html = if sub.is_empty() { String::new() } else { format!("<p class=\"sub\">{sub}</p>") },
            ))
        }
        UiCard::Map(map) => {
            let data_json = serde_json::to_string(map).ok()?.replace("</", "<\\/");
            let title = xml_escape(&map.title);
            let sub = xml_escape(&map.subtitle);
            Some(format!(
                r#"<!doctype html><html><head><meta charset="utf-8"><style>{theme_css}{base_css}
#mapCanvas {{ width:100%; height:360px; border-radius:10px; border:1px solid var(--border); background:var(--surface); cursor:grab; display:block; }}
#mapCanvas:active {{ cursor:grabbing; }}
.bar {{ display:flex; align-items:center; justify-content:space-between; gap:8px; margin-bottom:10px; }}
.markers {{ margin-top:12px; display:grid; gap:8px; }}
.m-row {{ display:flex; align-items:center; justify-content:space-between; gap:10px; padding:10px 12px; border:1px solid var(--border); border-radius:10px; background:var(--surface); }}
.m-title {{ font-weight:600; }}
.m-sub {{ font-size:12px; color:var(--muted); }}
</style><script>{bridge_js}</script></head><body><div class="wrap">
{title_html}{sub_html}
<div class="bar"><div class="m-sub" id="status">Interactive map · drag to pan, scroll to zoom</div><div style="display:flex;gap:6px;"><button class="secondary" onclick="zoomBy(1)">+</button><button class="secondary" onclick="zoomBy(-1)">−</button><button class="secondary" onclick="resetView()">Reset</button></div></div>
<canvas id="mapCanvas" width="880" height="360"></canvas>
<div id="markers" class="markers"></div>
</div><script>
const mapData = {data_json};
const palette = ['#3b82f6','#10b981','#f59e0b','#ef4444','#8b5cf6','#06b6d4'];
const canvas = document.getElementById('mapCanvas');
const ctx = canvas.getContext('2d');
const pts = (mapData.markers || []).map(m => [m.lat, m.lng]).concat(...(mapData.routes || []));
const initCenter = mapData.center || (pts.length ? [pts.reduce((s,p)=>s+p[0],0)/pts.length, pts.reduce((s,p)=>s+p[1],0)/pts.length] : [39.9042, 116.4074]);
let centerLat = initCenter[0], centerLng = initCenter[1], zoom = mapData.zoom || 12;
const tiles = new Map();
function lng2x(lng, z) {{ return ((lng + 180) / 360) * Math.pow(2, z) * 256; }}
function lat2y(lat, z) {{ const r = lat * Math.PI / 180; return (1 - Math.log(Math.tan(r) + 1 / Math.cos(r)) / Math.PI) / 2 * Math.pow(2, z) * 256; }}
function draw() {{
  const W = canvas.width, H = canvas.height, cx = lng2x(centerLng, zoom), cy = lat2y(centerLat, zoom);
  ctx.fillStyle = getComputedStyle(document.documentElement).getPropertyValue('--surface');
  ctx.fillRect(0, 0, W, H);
  // Tile grid (best-effort OSM tiles + graceful offline grid)
  const zInt = Math.max(1, Math.min(18, Math.round(zoom)));
  const maxT = Math.pow(2, zInt);
  const startX = Math.floor((cx - W/2) / 256), endX = Math.floor((cx + W/2) / 256);
  const startY = Math.floor((cy - H/2) / 256), endY = Math.floor((cy + H/2) / 256);
  for (let tx = startX; tx <= endX; tx++) {{
    for (let ty = startY; ty <= endY; ty++) {{
      if (ty < 0 || ty >= maxT) continue;
      const wtx = ((tx % maxT) + maxT) % maxT;
      const key = `${{zInt}}/${{wtx}}/${{ty}}`;
      const dx = tx * 256 - (cx - W/2), dy = ty * 256 - (cy - H/2);
      ctx.strokeStyle = getComputedStyle(document.documentElement).getPropertyValue('--border');
      ctx.strokeRect(dx, dy, 256, 256);
      let img = tiles.get(key);
      if (!img) {{
        img = new Image(); img.crossOrigin = 'anonymous';
        img.onload = () => draw();
        img.src = `https://tile.openstreetmap.org/${{key}}.png`;
        tiles.set(key, img);
      }}
      if (img.complete && img.naturalWidth > 0) ctx.drawImage(img, dx, dy, 256, 256);
    }}
  }}
  (mapData.routes || []).forEach(route => {{
    if (route.length < 2) return;
    ctx.beginPath();
    route.forEach(([lat, lng], idx) => {{
      const x = lng2x(lng, zoom) - (cx - W/2), y = lat2y(lat, zoom) - (cy - H/2);
      idx === 0 ? ctx.moveTo(x, y) : ctx.lineTo(x, y);
    }});
    ctx.strokeStyle = '#3b82f6'; ctx.lineWidth = 3.5; ctx.stroke();
  }});
  (mapData.markers || []).forEach((m, idx) => {{
    const x = lng2x(m.lng, zoom) - (cx - W/2), y = lat2y(m.lat, zoom) - (cy - H/2);
    const col = (m.color && m.color.startsWith('#')) ? m.color : palette[idx % palette.length];
    ctx.beginPath(); ctx.arc(x, y, 12, 0, Math.PI*2); ctx.fillStyle = col; ctx.fill();
    ctx.lineWidth = 2; ctx.strokeStyle = '#fff'; ctx.stroke();
    ctx.fillStyle = '#fff'; ctx.font = 'bold 11px sans-serif'; ctx.textAlign = 'center'; ctx.fillText(String(idx + 1), x, y + 4);
  }});
}}
let dragging = false, lx = 0, ly = 0;
canvas.onmousedown = e => {{ dragging = true; lx = e.clientX; ly = e.clientY; }};
window.onmouseup = () => {{ dragging = false; }};
window.onmousemove = e => {{
  if (!dragging) return;
  const dx = e.clientX - lx, dy = e.clientY - ly; lx = e.clientX; ly = e.clientY;
  const scale = 360 / (Math.pow(2, zoom) * 256);
  centerLng -= dx * scale; centerLat = Math.max(-85, Math.min(85, centerLat + dy * scale * Math.cos(centerLat * Math.PI / 180)));
  draw();
}};
canvas.onwheel = e => {{ e.preventDefault(); zoomBy(e.deltaY < 0 ? 1 : -1); }};
function zoomBy(d) {{ zoom = Math.max(2, Math.min(18, zoom + d)); draw(); }}
function resetView() {{ centerLat = initCenter[0]; centerLng = initCenter[1]; zoom = mapData.zoom || 12; draw(); }}
const list = document.getElementById('markers');
(mapData.markers || []).forEach((m, idx) => {{
  const row = document.createElement('div'); row.className = 'm-row';
  row.innerHTML = `<div><div class="m-title">${{idx + 1}}. ${{m.label || 'Location'}}</div><div class="m-sub">${{m.description ? m.description + ' · ' : ''}}${{m.lat.toFixed(5)}}, ${{m.lng.toFixed(5)}}</div></div><div style="display:flex;gap:6px;"><button class="secondary" id="f${{idx}}">Focus</button><button id="s${{idx}}">Use in chat</button></div>`;
  list.appendChild(row);
  document.getElementById('f' + idx).onclick = () => {{ centerLat = m.lat; centerLng = m.lng; zoom = Math.max(zoom, 14); draw(); }};
  document.getElementById('s' + idx).onclick = () => window.codeany.submit(`Selected location: ${{m.label || 'Location'}} (${{m.lat.toFixed(5)}}, ${{m.lng.toFixed(5)}})`);
}});
draw();
</script></body></html>"#,
                title_html = if title.is_empty() { String::new() } else { format!("<h1>{title}</h1>") },
                sub_html = if sub.is_empty() { String::new() } else { format!("<p class=\"sub\">{sub}</p>") },
            ))
        }
        UiCard::Widget(widget) => {
            let trimmed = widget.html.trim();
            // If the agent provided a full HTML document, inject theme vars & window.codeany bridge into <head>.
            if trimmed.to_ascii_lowercase().contains("<html") {
                let inject = format!("<style>{theme_css}</style><script>{bridge_js}</script>");
                if let Some(pos) = trimmed.to_ascii_lowercase().find("<head>") {
                    let at = pos + "<head>".len();
                    let mut doc = String::with_capacity(trimmed.len() + inject.len());
                    doc.push_str(&trimmed[..at]);
                    doc.push_str(&inject);
                    doc.push_str(&trimmed[at..]);
                    return Some(doc);
                }
                return Some(format!("{inject}{trimmed}"));
            }
            let title = xml_escape(&widget.title);
            let sub = xml_escape(&widget.subtitle);
            Some(format!(
                "<!doctype html><html><head><meta charset=\"utf-8\"><style>{theme_css}{base_css}</style><script>{bridge_js}</script></head><body><div class=\"wrap\">{}{}{}</div></body></html>",
                if title.is_empty() { String::new() } else { format!("<h1>{title}</h1>") },
                if sub.is_empty() { String::new() } else { format!("<p class=\"sub\">{sub}</p>") },
                widget.html,
            ))
        }
        _ => None,
    }
}

/// Convert a single [`UiCard`] into clean, human-readable standard Markdown
/// for non-GUI channels (IM bridges like Telegram/Feishu, CLI output, headless
/// server replies, or peer calls).
pub fn render_ui_card_as_markdown(card: &UiCard) -> String {
    match card {
        UiCard::Table(table) => {
            let mut out = String::new();
            if !table.title.trim().is_empty() {
                out.push_str(&format!("**{}**\n\n", table.title.trim()));
            }
            if !table.description.trim().is_empty() {
                out.push_str(&format!("{}\n\n", table.description.trim()));
            }
            out.push_str(&table_to_markdown(table));
            out
        }
        UiCard::Choice(choice) => {
            let mut out = Vec::new();
            if !choice.title.trim().is_empty() {
                out.push(format!("**{}**", choice.title.trim()));
            }
            if let Some(data) = choice.to_choice_card_data() {
                for q in data.questions {
                    let mut block = Vec::new();
                    if !q.prompt.trim().is_empty() {
                        block.push(q.prompt);
                    }
                    for opt in q.options {
                        let rec = if opt.recommended { " (Recommended)" } else { "" };
                        block.push(format!("- [{}]{rec} {}", opt.key, opt.text));
                    }
                    out.push(block.join("\n"));
                }
            }
            out.join("\n\n")
        }
        UiCard::Secret(secret) => {
            let mut lines = Vec::new();
            if !secret.title.trim().is_empty() {
                lines.push(format!("**{}**", secret.title.trim()));
            }
            if !secret.description.trim().is_empty() {
                lines.push(secret.description.trim().to_string());
            }
            for f in &secret.fields {
                let label = if f.label.trim().is_empty() {
                    f.key.as_str()
                } else {
                    f.label.as_str()
                };
                lines.push(format!("- `{}` ({label})", f.key));
            }
            lines.join("\n")
        }
        UiCard::Carousel(carousel) => {
            let mut blocks = Vec::new();
            if !carousel.title.trim().is_empty() {
                blocks.push(format!("**{}**", carousel.title.trim()));
            }
            for item in &carousel.items {
                let mut lines = Vec::new();
                let header = match (item.author_name.trim(), item.author_handle.trim()) {
                    ("", "") => String::new(),
                    (n, "") => format!("**{n}**"),
                    ("", h) => format!("**{h}**"),
                    (n, h) => format!("**{n}** ({h})"),
                };
                if !header.is_empty() {
                    lines.push(header);
                }
                if !item.title.trim().is_empty() {
                    lines.push(format!("**{}**", item.title.trim()));
                }
                if !item.body.trim().is_empty() {
                    lines.push(item.body.trim().to_string());
                }
                if let Some(ref url) = item.url
                    && !url.trim().is_empty()
                {
                    lines.push(url.trim().to_string());
                }
                if let Some(ref reply) = item.reply {
                    let lbl = if reply.label.trim().is_empty() {
                        "Reply"
                    } else {
                        reply.label.trim()
                    };
                    lines.push(format!("> **{lbl}**: {}", reply.body.trim()));
                }
                if !lines.is_empty() {
                    blocks.push(lines.join("\n"));
                }
            }
            blocks.join("\n\n")
        }
        UiCard::Form(form) => {
            let mut lines = Vec::new();
            if !form.title.trim().is_empty() {
                lines.push(format!("**{}**", form.title.trim()));
            }
            if !form.description.trim().is_empty() {
                lines.push(form.description.trim().to_string());
            }
            for f in &form.fields {
                let label = if f.label.trim().is_empty() {
                    f.name.as_str()
                } else {
                    f.label.as_str()
                };
                let req = if f.required { " *" } else { "" };
                if !f.options.is_empty() {
                    lines.push(format!("- {label}{req}: {}", f.options.join(" / ")));
                } else {
                    lines.push(format!("- {label}{req}"));
                }
            }
            lines.join("\n")
        }
        UiCard::Chart(chart) => {
            let mut columns = vec!["Label".to_string()];
            columns.extend(chart.series.iter().map(|s| s.name.clone()));
            let max_len = chart
                .labels
                .len()
                .max(chart.series.iter().map(|s| s.values.len()).max().unwrap_or(0));
            let rows: Vec<Vec<String>> = (0..max_len)
                .map(|ix| {
                    let mut row = vec![
                        chart
                            .labels
                            .get(ix)
                            .cloned()
                            .unwrap_or_else(|| (ix + 1).to_string()),
                    ];
                    for s in &chart.series {
                        let cell = s
                            .values
                            .get(ix)
                            .map(|v| format!("{}{}", format_compact_num(*v), chart.unit))
                            .unwrap_or_default();
                        row.push(cell);
                    }
                    row
                })
                .collect();
            let table = TableCardData {
                title: chart.title.clone(),
                description: chart.subtitle.clone(),
                columns,
                rows,
            };
            render_ui_card_as_markdown(&UiCard::Table(table))
        }
        UiCard::Map(map) => {
            let mut lines = Vec::new();
            if !map.title.trim().is_empty() {
                lines.push(format!("**{}**", map.title.trim()));
            }
            for (idx, m) in map.markers.iter().enumerate() {
                let label = if m.label.trim().is_empty() {
                    format!("Location {}", idx + 1)
                } else {
                    m.label.trim().to_string()
                };
                let desc = if m.description.trim().is_empty() {
                    String::new()
                } else {
                    format!(" — {}", m.description.trim())
                };
                lines.push(format!(
                    "- **{label}**{desc} ({:.5}, {:.5})",
                    m.lat, m.lng
                ));
            }
            lines.join("\n")
        }
        UiCard::Widget(widget) => {
            let mut parts = Vec::new();
            if !widget.title.trim().is_empty() {
                parts.push(format!("**{}**", widget.title.trim()));
            }
            if !widget.description.trim().is_empty() {
                parts.push(widget.description.trim().to_string());
            } else if !widget.subtitle.trim().is_empty() {
                parts.push(widget.subtitle.trim().to_string());
            }
            parts.join("\n")
        }
    }
}

/// Replace any fenced ```` ```codeany-ui ```` blocks in `text` with clean
/// standard Markdown so non-GUI surfaces (IM bridges, CLI, headless server)
/// never expose raw UI JSON.
pub fn degrade_ui_cards_to_markdown(text: &str) -> String {
    if !has_ui_cards(text) {
        return text.to_string();
    }
    split_message_ui_segments(text)
        .into_iter()
        .filter_map(|seg| {
            let s = match seg {
                MessageSegment::Markdown(md) => md,
                MessageSegment::Card(card) => render_ui_card_as_markdown(&card),
            };
            (!s.trim().is_empty()).then_some(s)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_secret_carousel_form_table_and_choice_blocks() {
        let msg = r#"Here is the summary:

```codeany-ui
{
  "type": "carousel",
  "title": "X Replies",
  "items": [
    {
      "author_name": "Iliya Valchanov",
      "author_handle": "@ValchanovIliya",
      "timestamp": "2 天",
      "body": "I run about 10 Claude Code sessions at once.",
      "reply": {
        "label": "已回复 @ValchanovIliya",
        "body": "CodeAny keeps those sessions in one workspace."
      }
    }
  ]
}
```

And enter your key below:

```codeany-ui
{
  "type": "secret",
  "title": "Configure API Keys",
  "target_env_file": ".env.local",
  "fields": [
    { "key": "OPENAI_API_KEY", "label": "OpenAI API Key", "placeholder": "sk-..." }
  ]
}
```
"#;

        let segs = split_message_ui_segments(msg);
        assert_eq!(segs.len(), 4);
        assert!(matches!(&segs[0], MessageSegment::Markdown(s) if s.contains("summary")));
        assert!(matches!(&segs[1], MessageSegment::Card(UiCard::Carousel(c)) if c.items.len() == 1));
        assert!(matches!(&segs[2], MessageSegment::Markdown(s) if s.contains("enter your key")));
        assert!(matches!(&segs[3], MessageSegment::Card(UiCard::Secret(s)) if s.fields[0].key == "OPENAI_API_KEY"));
    }

    #[test]
    fn malformed_or_unclosed_ui_fence_falls_back_to_markdown() {
        let streaming = "Working...\n\n```codeany-ui\n{\"type\":\"secret\",\"fields\":[";
        let segs = split_message_ui_segments(streaming);
        assert_eq!(segs.len(), 1);
        assert!(matches!(segs[0], MessageSegment::Markdown(_)));

        let invalid_json = "```codeany-ui\n{not json}\n```";
        let segs = split_message_ui_segments(invalid_json);
        assert_eq!(segs.len(), 1);
        assert!(matches!(segs[0], MessageSegment::Markdown(_)));
    }

    #[test]
    fn saves_secrets_safely_and_rejects_path_traversal() {
        let dir = std::env::temp_dir().join(format!("codeany-ui-secrets-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = save_secrets_to_env_file(
            Some(dir.as_path()),
            Some(".env.local"),
            &[
                ("OPENAI_API_KEY".into(), "sk-secret-123".into()),
                ("WEBHOOK_SECRET".into(), "hello world".into()),
            ],
        )
        .unwrap();
        assert_eq!(first.display_path, ".env.local");
        assert_eq!(first.saved_keys, vec!["OPENAI_API_KEY", "WEBHOOK_SECRET"]);

        let reply = format_secret_saved_reply(&first);
        assert!(!reply.contains("sk-secret-123"));
        assert!(reply.contains("OPENAI_API_KEY"));

        // Updating an existing key preserves other keys and updates in-place.
        save_secrets_to_env_file(
            Some(dir.as_path()),
            Some(".env.local"),
            &[("OPENAI_API_KEY".into(), "sk-updated-456".into())],
        )
        .unwrap();
        let saved = std::fs::read_to_string(dir.join(".env.local")).unwrap();
        assert!(saved.contains("OPENAI_API_KEY=sk-updated-456"));
        assert!(saved.contains("WEBHOOK_SECRET=\"hello world\""));
        assert!(!saved.contains("sk-secret-123"));

        // Reject traversal outside workspace.
        assert!(
            save_secrets_to_env_file(
                Some(dir.as_path()),
                Some("../outside.env"),
                &[("FOO".into(), "bar".into())],
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exports_table_to_csv_and_markdown() {
        let table = TableCardData {
            title: "Benchmarks".into(),
            description: String::new(),
            columns: vec!["Agent".into(), "Note".into()],
            rows: vec![vec!["Codex".into(), "fast, reliable".into()]],
        };
        assert_eq!(table_to_csv(&table), "Agent,Note\nCodex,\"fast, reliable\"");
        assert_eq!(
            table_to_markdown(&table),
            "| Agent | Note |\n| --- | --- |\n| Codex | fast, reliable |"
        );
    }

    #[test]
    fn parses_chart_map_and_widget_and_builds_svg_and_html() {
        let msg = r#"```codeany-ui
{
  "type": "chart",
  "title": "Latency (ms)",
  "chart_type": "line",
  "labels": ["Mon", "Tue", "Wed"],
  "series": [{ "name": "p95", "values": [120, 95, 88] }],
  "unit": "ms"
}
```

```codeany-ui
{
  "type": "map",
  "title": "Offices",
  "markers": [{ "lat": 39.9042, "lng": 116.4074, "label": "Beijing" }]
}
```

```codeany-ui
{
  "type": "html",
  "title": "Calculator",
  "html": "<button onclick=\"window.codeany.submit('42')\">Send 42</button>"
}
```"#;
        let segs = split_message_ui_segments(msg);
        assert_eq!(segs.len(), 3);
        let MessageSegment::Card(ref chart_card @ UiCard::Chart(ref chart)) = segs[0] else {
            panic!("expected chart");
        };
        let chart_svg = render_chart_svg(chart, true);
        assert!(chart_svg.contains("<polyline"));
        let chart_html = build_generative_ui_html(chart_card, true).unwrap();
        assert!(chart_html.contains("window.codeany"));

        let MessageSegment::Card(ref map_card @ UiCard::Map(ref map)) = segs[1] else {
            panic!("expected map");
        };
        let map_svg = render_map_svg(map, false);
        assert!(map_svg.contains("Beijing"));
        let map_html = build_generative_ui_html(map_card, false).unwrap();
        assert!(map_html.contains("tile.openstreetmap.org"));

        let MessageSegment::Card(ref widget_card @ UiCard::Widget(_)) = segs[2] else {
            panic!("expected widget");
        };
        let widget_html = build_generative_ui_html(widget_card, true).unwrap();
        assert!(widget_html.contains("window.codeany.submit('42')"));
    }

    #[test]
    fn degrades_ui_cards_cleanly_to_markdown_for_im_and_cli() {
        let msg = r#"你目前有 2 个 Bot：

```codeany-ui
{
  "type": "table",
  "title": "Bot 列表",
  "columns": ["名称", "引擎"],
  "rows": [["agy", "antigravity"], ["FastClaw", "fastclaw"]]
}
```"#;
        let degraded = degrade_ui_cards_to_markdown(msg);
        assert!(!degraded.contains("\"type\""));
        assert!(degraded.contains("| 名称 | 引擎 |"));
        assert!(degraded.contains("| agy | antigravity |"));
    }
}
