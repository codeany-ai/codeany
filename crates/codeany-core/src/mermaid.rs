//! Pure-Rust Mermaid diagram parser and layout engine.
//!
//! Parses common Mermaid diagram types (`flowchart`/`graph`, `stateDiagram`,
//! `sequenceDiagram`, `classDiagram`, `erDiagram`, `pie`, `mindmap`, `timeline`)
//! into typed, theme-agnostic models and computes clean 2D coordinates so the
//! GPUI desktop frontend can render crisp, CJK-friendly diagrams natively with
//! zero WebView or external network dependencies.

use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq)]
pub enum MermaidDiagram {
    Flowchart(FlowchartDiagram),
    Sequence(SequenceDiagram),
    Class(ClassDiagram),
    Er(ErDiagram),
    Pie(PieDiagram),
    Mindmap(MindmapDiagram),
    Timeline(TimelineDiagram),
}

impl MermaidDiagram {
    /// Short human-readable diagram kind badge (e.g. `"flowchart"`, `"sequence"`).
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Flowchart(f) => {
                if f.is_state_diagram {
                    "state"
                } else {
                    "flowchart"
                }
            }
            Self::Sequence(_) => "sequence",
            Self::Class(_) => "class",
            Self::Er(_) => "er",
            Self::Pie(_) => "pie",
            Self::Mindmap(_) => "mindmap",
            Self::Timeline(_) => "timeline",
        }
    }
}

// -----------------------------------------------------------------------------
// Shared text & color helpers
// -----------------------------------------------------------------------------

/// Normalize Mermaid label text: strip surrounding quotes/markdown delimiters,
/// decode common HTML entities, and split `<br/>` / `<br>` / `\n` into lines.
pub fn normalize_label_lines(raw: &str) -> Vec<String> {
    let mut s = raw.trim().to_string();
    // Strip Mermaid markdown string wrapper: "`...`"
    if s.starts_with("\"`") && s.ends_with("`\"") && s.len() >= 4 {
        s = s[2..s.len() - 2].to_string();
    } else if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    {
        s = s[1..s.len() - 1].to_string();
    }

    // Normalize line breaks (<br/>, <br />, <br>, <BR>, literal \n).
    let mut normalized = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &s[i..];
            if let Some(end) = rest.find('>') {
                let tag = rest[1..end].trim();
                let lower = tag.to_ascii_lowercase();
                if lower == "br" || lower == "br/" || lower == "br /" {
                    normalized.push('\n');
                    i += end + 1;
                    continue;
                }
            }
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'n' {
            normalized.push('\n');
            i += 2;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        normalized.push(ch);
        i += ch.len_utf8();
    }

    // Decode common HTML/Mermaid entities.
    let decoded = normalized
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("#quot;", "\"")
        .replace("#amp;", "&")
        .replace("#lt;", "<")
        .replace("#gt;", ">");

    let lines: Vec<String> = decoded
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();

    if lines.is_empty() {
        vec![raw.trim().to_string()]
    } else {
        lines
    }
}

/// Approximate visual width of a string in "em" units (CJK/wide chars ~1.05, ASCII ~0.58).
pub fn estimate_text_em(text: &str) -> f32 {
    let mut w = 0.0f32;
    for c in text.chars() {
        w += char_width_em(c);
    }
    w
}

fn char_width_em(c: char) -> f32 {
    let cp = c as u32;
    let is_wide = (0x1100..=0x115F).contains(&cp)
        || (0x2E80..=0x303E).contains(&cp)
        || (0x3041..=0x33FF).contains(&cp)
        || (0x3400..=0x4DBF).contains(&cp)
        || (0x4E00..=0xA4CF).contains(&cp)
        || (0xAC00..=0xD7AF).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE10..=0xFE6F).contains(&cp)
        || (0xFF00..=0xFF60).contains(&cp)
        || (0xFFE0..=0xFFE6).contains(&cp)
        || (0x1F300..=0x1FAFF).contains(&cp);
    if is_wide {
        1.04
    } else if c.is_ascii_uppercase() || matches!(c, 'W' | 'M' | '@' | '%' | '&') {
        0.66
    } else if matches!(c, 'i' | 'l' | 'I' | '1' | '.' | ',' | ':' | ';' | '|' | '!' | ' ') {
        0.34
    } else {
        0.56
    }
}

/// Soft-wrap any line wider than `max_em` so GPUI wrapping matches our measured box height.
pub fn wrap_lines_to_em(lines: &[String], max_em: f32) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        if estimate_text_em(line) <= max_em {
            out.push(line.clone());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0.0f32;
        let mut last_break_byte: Option<usize> = None;
        for ch in line.chars() {
            let cw = char_width_em(ch);
            if cur_w + cw > max_em && !cur.is_empty() {
                if let Some(bp) = last_break_byte
                    && bp > 0
                    && bp < cur.len()
                {
                    let head = cur[..bp].trim_end().to_string();
                    let tail = cur[bp..].trim_start().to_string();
                    if !head.is_empty() {
                        out.push(head);
                    }
                    cur = tail;
                    cur_w = estimate_text_em(&cur);
                    last_break_byte = None;
                } else {
                    out.push(cur.trim().to_string());
                    cur = String::new();
                    cur_w = 0.0;
                    last_break_byte = None;
                }
            }
            cur.push(ch);
            cur_w += cw;
            if ch.is_whitespace() || matches!(ch, '/' | '-' | ',' | '，' | '、' | '；' | '+' | ')') {
                last_break_byte = Some(cur.len());
            }
        }
        if !cur.trim().is_empty() {
            out.push(cur.trim().to_string());
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Strip `%% ...` comments outside quotes and `%%{init:...}%%` blocks.
fn strip_mermaid_comments(source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_init = false;
    for raw_line in source.lines() {
        let trimmed = raw_line.trim();
        if in_init {
            if trimmed.contains("}%%") {
                in_init = false;
            }
            continue;
        }
        if trimmed.starts_with("%%{") {
            if !trimmed.contains("}%%") {
                in_init = true;
            }
            continue;
        }
        if trimmed.starts_with("%%") {
            continue;
        }
        // Strip inline `%%` outside quotes.
        let mut in_quote = false;
        let mut cut = raw_line.len();
        let bytes = raw_line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'"' => in_quote = !in_quote,
                b'%' if !in_quote && i + 1 < bytes.len() && bytes[i + 1] == b'%' => {
                    cut = i;
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        let cleaned = raw_line[..cut].trim_end();
        if !cleaned.trim().is_empty() {
            out.push(cleaned.to_string());
        }
    }
    out
}

fn parse_hex_color(raw: &str) -> Option<u32> {
    let hex = raw.trim().strip_prefix('#')?;
    if hex.len() == 3 {
        let mut full = String::with_capacity(6);
        for c in hex.chars() {
            full.push(c);
            full.push(c);
        }
        u32::from_str_radix(&full, 16).ok()
    } else if hex.len() == 6 {
        u32::from_str_radix(hex, 16).ok()
    } else {
        None
    }
}

// -----------------------------------------------------------------------------
// Entry point
// -----------------------------------------------------------------------------

/// Parse a Mermaid source block into a structured [`MermaidDiagram`].
/// Returns `None` when empty, unrecognised, or still incomplete (e.g. while streaming).
pub fn parse_mermaid(source: &str) -> Option<MermaidDiagram> {
    let lines = strip_mermaid_comments(source);
    let first = lines.first()?.trim();
    let lower = first.to_ascii_lowercase();

    if lower.starts_with("flowchart") || lower.starts_with("graph") {
        let flow = parse_flowchart(&lines)?;
        return Some(MermaidDiagram::Flowchart(flow));
    }
    if lower.starts_with("statediagram") {
        let state = parse_state_diagram(&lines)?;
        return Some(MermaidDiagram::Flowchart(state));
    }
    if lower.starts_with("sequencediagram") {
        let seq = parse_sequence_diagram(&lines)?;
        return Some(MermaidDiagram::Sequence(seq));
    }
    if lower.starts_with("classdiagram") {
        let cls = parse_class_diagram(&lines)?;
        return Some(MermaidDiagram::Class(cls));
    }
    if lower.starts_with("erdiagram") {
        let er = parse_er_diagram(&lines)?;
        return Some(MermaidDiagram::Er(er));
    }
    if lower == "pie" || lower.starts_with("pie ") || lower.starts_with("pie\t") {
        let pie = parse_pie_diagram(&lines)?;
        return Some(MermaidDiagram::Pie(pie));
    }
    if lower == "mindmap" || lower.starts_with("mindmap ") {
        let mm = parse_mindmap_diagram(&lines)?;
        return Some(MermaidDiagram::Mindmap(mm));
    }
    if lower == "timeline" || lower.starts_with("timeline ") {
        let tl = parse_timeline_diagram(&lines)?;
        return Some(MermaidDiagram::Timeline(tl));
    }

    None
}

// -----------------------------------------------------------------------------
// 1. Flowchart / Graph / State Diagram
// -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlowDirection {
    #[default]
    TopDown,
    BottomUp,
    LeftRight,
    RightLeft,
}

impl FlowDirection {
    pub fn is_horizontal(self) -> bool {
        matches!(self, Self::LeftRight | Self::RightLeft)
    }

    fn from_token(tok: &str) -> Option<Self> {
        match tok.to_ascii_uppercase().as_str() {
            "TD" | "TB" => Some(Self::TopDown),
            "BT" => Some(Self::BottomUp),
            "LR" => Some(Self::LeftRight),
            "RL" => Some(Self::RightLeft),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NodeShape {
    #[default]
    Rect,
    Rounded,
    Stadium,
    Subroutine,
    Cylinder,
    Circle,
    DoubleCircle,
    Diamond,
    Hexagon,
    Asymmetric,
    StateStart,
    StateEnd,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeStyle {
    pub fill: Option<u32>,
    pub stroke: Option<u32>,
    pub text: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FlowNode {
    pub id: String,
    pub lines: Vec<String>,
    pub shape: NodeShape,
    pub style: NodeStyle,
    pub explicit_label: bool,
    pub subgraph: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EdgeLineStyle {
    #[default]
    Solid,
    Dashed,
    Thick,
    Invisible,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EdgeArrowKind {
    #[default]
    Arrow,
    None,
    Bidirectional,
    Cross,
    Circle,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FlowEdge {
    pub from: usize,
    pub to: usize,
    pub label: Option<String>,
    pub line_style: EdgeLineStyle,
    pub arrow: EdgeArrowKind,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FlowSubgraph {
    pub id: String,
    pub title: String,
    pub parent: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FlowchartDiagram {
    pub direction: FlowDirection,
    pub is_state_diagram: bool,
    pub nodes: Vec<FlowNode>,
    pub edges: Vec<FlowEdge>,
    pub subgraphs: Vec<FlowSubgraph>,
}

struct FlowBuilder {
    direction: FlowDirection,
    is_state_diagram: bool,
    nodes: Vec<FlowNode>,
    node_index: HashMap<String, usize>,
    edges: Vec<FlowEdge>,
    subgraphs: Vec<FlowSubgraph>,
    subgraph_stack: Vec<usize>,
    class_defs: HashMap<String, NodeStyle>,
    pending_classes: Vec<(String, String)>,
}

impl FlowBuilder {
    fn new(direction: FlowDirection, is_state_diagram: bool) -> Self {
        Self {
            direction,
            is_state_diagram,
            nodes: Vec::new(),
            node_index: HashMap::new(),
            edges: Vec::new(),
            subgraphs: Vec::new(),
            subgraph_stack: Vec::new(),
            class_defs: HashMap::new(),
            pending_classes: Vec::new(),
        }
    }

    fn upsert_node(
        &mut self,
        id: &str,
        label_lines: Option<Vec<String>>,
        shape: Option<NodeShape>,
    ) -> usize {
        let current_sg = self.subgraph_stack.last().copied();
        if let Some(&idx) = self.node_index.get(id) {
            let node = &mut self.nodes[idx];
            if let Some(lines) = label_lines
                && (!node.explicit_label || !lines.is_empty())
            {
                node.lines = lines;
                node.explicit_label = true;
            }
            if let Some(sh) = shape {
                node.shape = sh;
            }
            if node.subgraph.is_none() && current_sg.is_some() {
                node.subgraph = current_sg;
            }
            return idx;
        }
        let explicit_label = label_lines.is_some();
        let lines = label_lines.unwrap_or_else(|| vec![id.to_string()]);
        let idx = self.nodes.len();
        self.nodes.push(FlowNode {
            id: id.to_string(),
            lines,
            shape: shape.unwrap_or(NodeShape::Rect),
            style: NodeStyle::default(),
            explicit_label,
            subgraph: current_sg,
        });
        self.node_index.insert(id.to_string(), idx);
        idx
    }

    fn apply_class_style(&mut self, node_id: &str, class_name: &str) {
        self.pending_classes
            .push((node_id.to_string(), class_name.to_string()));
    }

    fn finish(mut self) -> Option<FlowchartDiagram> {
        for (node_id, class_name) in self.pending_classes {
            if let (Some(&idx), Some(&style)) = (
                self.node_index.get(&node_id),
                self.class_defs.get(&class_name),
            ) {
                let dst = &mut self.nodes[idx].style;
                if dst.fill.is_none() {
                    dst.fill = style.fill;
                }
                if dst.stroke.is_none() {
                    dst.stroke = style.stroke;
                }
                if dst.text.is_none() {
                    dst.text = style.text;
                }
            }
        }
        if self.nodes.is_empty() {
            return None;
        }
        Some(FlowchartDiagram {
            direction: self.direction,
            is_state_diagram: self.is_state_diagram,
            nodes: self.nodes,
            edges: self.edges,
            subgraphs: self.subgraphs,
        })
    }
}

fn parse_style_props(props: &str) -> NodeStyle {
    let mut style = NodeStyle::default();
    for part in props.split(',') {
        let Some((k, v)) = part.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        match key.as_str() {
            "fill" => style.fill = parse_hex_color(val),
            "stroke" => style.stroke = parse_hex_color(val),
            "color" => style.text = parse_hex_color(val),
            _ => {}
        }
    }
    style
}

/// Split a single line by `;` outside quotes and balanced bracket delimiters.
fn split_statements(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut start = 0usize;
    let mut in_quote = false;
    let mut depth_sq = 0i32;
    let mut depth_paren = 0i32;
    let mut depth_brace = 0i32;

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'"' => in_quote = !in_quote,
            b'[' if !in_quote => depth_sq += 1,
            b']' if !in_quote => depth_sq = (depth_sq - 1).max(0),
            b'(' if !in_quote => depth_paren += 1,
            b')' if !in_quote => depth_paren = (depth_paren - 1).max(0),
            b'{' if !in_quote => depth_brace += 1,
            b'}' if !in_quote => depth_brace = (depth_brace - 1).max(0),
            b';' if !in_quote && depth_sq == 0 && depth_paren == 0 && depth_brace == 0 => {
                let s = line[start..i].trim();
                if !s.is_empty() {
                    out.push(s);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = line[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn parse_flowchart(lines: &[String]) -> Option<FlowchartDiagram> {
    let header = lines.first()?.trim();
    let mut header_parts = header.split_whitespace();
    let _kw = header_parts.next()?;
    let direction = header_parts
        .next()
        .and_then(|tok| FlowDirection::from_token(tok.trim_end_matches(';')))
        .unwrap_or(FlowDirection::TopDown);

    let mut builder = FlowBuilder::new(direction, false);

    for raw_line in &lines[1..] {
        for stmt in split_statements(raw_line) {
            let trimmed = stmt.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();

            if lower.starts_with("subgraph ") || lower == "subgraph" {
                let rest = trimmed["subgraph".len()..].trim();
                let (sg_id, sg_title) = parse_subgraph_header(rest, builder.subgraphs.len());
                let parent = builder.subgraph_stack.last().copied();
                let sg_idx = builder.subgraphs.len();
                builder.subgraphs.push(FlowSubgraph {
                    id: sg_id,
                    title: sg_title,
                    parent,
                });
                builder.subgraph_stack.push(sg_idx);
                continue;
            }
            if lower == "end" {
                builder.subgraph_stack.pop();
                continue;
            }
            if lower.starts_with("direction ") {
                if builder.subgraph_stack.is_empty()
                    && let Some(dir) = trimmed["direction".len()..]
                        .trim()
                        .split_whitespace()
                        .next()
                        .and_then(FlowDirection::from_token)
                {
                    builder.direction = dir;
                }
                continue;
            }
            if lower.starts_with("classdef ") {
                let rest = trimmed["classdef".len()..].trim();
                if let Some((name, props)) = rest.split_once(char::is_whitespace) {
                    builder
                        .class_defs
                        .insert(name.trim().to_string(), parse_style_props(props));
                }
                continue;
            }
            if lower.starts_with("class ") {
                let rest = trimmed["class".len()..].trim();
                if let Some((ids, cls)) = rest.split_once(char::is_whitespace) {
                    let cls_name = cls.trim();
                    for id in ids.split(',') {
                        let id = id.trim();
                        if !id.is_empty() {
                            builder.apply_class_style(id, cls_name);
                        }
                    }
                }
                continue;
            }
            if lower.starts_with("style ") {
                let rest = trimmed["style".len()..].trim();
                if let Some((id, props)) = rest.split_once(char::is_whitespace) {
                    let style = parse_style_props(props);
                    let idx = builder.upsert_node(id.trim(), None, None);
                    builder.nodes[idx].style = style;
                }
                continue;
            }
            if lower.starts_with("linkstyle ")
                || lower.starts_with("click ")
                || lower.starts_with("acctitle")
                || lower.starts_with("accdescr")
            {
                continue;
            }

            parse_flowchart_statement(trimmed, &mut builder);
        }
    }

    builder.finish()
}

fn parse_subgraph_header(rest: &str, index: usize) -> (String, String) {
    if rest.is_empty() {
        return (format!("sg_{index}"), format!("Group {}", index + 1));
    }
    // Forms:
    //   `id ["Title"]` or `id[Title]`
    //   `"Title"`
    //   `Title words`
    if let Some(bracket_pos) = rest.find('[')
        && rest.ends_with(']')
    {
        let id = rest[..bracket_pos].trim();
        let inner = &rest[bracket_pos + 1..rest.len() - 1];
        let title = normalize_label_lines(inner).join(" ");
        let id_str = if id.is_empty() {
            format!("sg_{index}")
        } else {
            id.to_string()
        };
        return (id_str, title);
    }
    let title = normalize_label_lines(rest).join(" ");
    let id = title
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect::<String>();
    (
        if id.is_empty() {
            format!("sg_{index}")
        } else {
            id
        },
        title,
    )
}

#[derive(Clone, Debug)]
struct ParsedEdgeOp {
    line_style: EdgeLineStyle,
    arrow: EdgeArrowKind,
    label: Option<String>,
}

/// Parse a chain of node groups connected by edge operators:
/// `A["..."] --> B["..."] -->|yes| C & D`
fn parse_flowchart_statement(stmt: &str, builder: &mut FlowBuilder) {
    let mut pos = 0usize;
    let mut prev_group: Option<Vec<usize>> = None;

    while pos < stmt.len() {
        skip_ws(stmt, &mut pos);
        if pos >= stmt.len() {
            break;
        }

        if let Some(prev) = prev_group.take() {
            // Expect an edge operator next.
            if let Some((op, next_pos)) = parse_edge_operator(stmt, pos) {
                pos = next_pos;
                skip_ws(stmt, &mut pos);
                let Some((targets, after_targets)) = parse_node_group(stmt, pos, builder) else {
                    break;
                };
                for &from in &prev {
                    for &to in &targets {
                        builder.edges.push(FlowEdge {
                            from,
                            to,
                            label: op.label.clone(),
                            line_style: op.line_style,
                            arrow: op.arrow,
                        });
                    }
                }
                pos = after_targets;
                prev_group = Some(targets);
            } else {
                break;
            }
        } else {
            let Some((group, next_pos)) = parse_node_group(stmt, pos, builder) else {
                break;
            };
            pos = next_pos;
            prev_group = Some(group);
        }
    }
}

fn skip_ws(s: &str, pos: &mut usize) {
    while *pos < s.len() {
        let ch = s[*pos..].chars().next().unwrap();
        if ch.is_whitespace() {
            *pos += ch.len_utf8();
        } else {
            break;
        }
    }
}

/// Parse one or more nodes separated by `&`: `A["foo"] & B["bar"]`.
fn parse_node_group(
    s: &str,
    mut pos: usize,
    builder: &mut FlowBuilder,
) -> Option<(Vec<usize>, usize)> {
    let mut ids = Vec::new();
    loop {
        skip_ws(s, &mut pos);
        let (node_idx, next_pos) = parse_node_spec(s, pos, builder)?;
        ids.push(node_idx);
        pos = next_pos;
        skip_ws(s, &mut pos);
        if s[pos..].starts_with('&') {
            pos += 1;
            continue;
        }
        break;
    }
    Some((ids, pos))
}

fn is_node_id_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')
}

/// Parse a single node reference / declaration like `A["1. 多源信号采集<br/>(...)"]` or `B` or `C{Decision}:::cls`.
fn parse_node_spec(
    s: &str,
    pos: usize,
    builder: &mut FlowBuilder,
) -> Option<(usize, usize)> {
    let rest = &s[pos..];
    if rest.is_empty() {
        return None;
    }

    // Consume node ID, stopping before edge operators (`--`, `-.`, `==`, `<-`, `~~`) or shape openers.
    let mut id_len = 0usize;
    let bytes = rest.as_bytes();
    while id_len < bytes.len() {
        // Stop before `:::` class shorthand or edge operators starting with `-` / `=` / `<` / `~`.
        if rest[id_len..].starts_with(":::") {
            break;
        }
        if id_len > 0
            && (rest[id_len..].starts_with("-->")
                || rest[id_len..].starts_with("---")
                || rest[id_len..].starts_with("-.-")
                || rest[id_len..].starts_with("-.->")
                || rest[id_len..].starts_with("--")
                || rest[id_len..].starts_with("==")
                || rest[id_len..].starts_with("<-")
                || rest[id_len..].starts_with("~~"))
        {
            break;
        }
        let ch = rest[id_len..].chars().next().unwrap();
        if !is_node_id_char(ch) {
            break;
        }
        id_len += ch.len_utf8();
    }

    if id_len == 0 {
        return None;
    }

    let id = rest[..id_len].trim_end_matches('-');
    if id.is_empty() {
        return None;
    }
    let mut cur = pos + id.len();

    // Check for shape/label delimiter immediately following the ID (or v11 `@{ ... }`).
    let mut label_lines: Option<Vec<String>> = None;
    let mut shape: Option<NodeShape> = None;

    if let Some((parsed_label, parsed_shape, after_shape)) = parse_node_shape(s, cur) {
        label_lines = Some(parsed_label);
        shape = Some(parsed_shape);
        cur = after_shape;
    }

    let idx = builder.upsert_node(id, label_lines, shape);

    // Optional `:::className` suffix.
    if s[cur..].starts_with(":::") {
        let cls_start = cur + 3;
        let cls_len = s[cls_start..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
            .map(char::len_utf8)
            .sum::<usize>();
        if cls_len > 0 {
            let cls_name = &s[cls_start..cls_start + cls_len];
            builder.apply_class_style(id, cls_name);
            cur = cls_start + cls_len;
        }
    }

    Some((idx, cur))
}

fn parse_node_shape(s: &str, pos: usize) -> Option<(Vec<String>, NodeShape, usize)> {
    let rest = &s[pos..];

    // Mermaid v11 syntax: `@{ shape: ..., label: "..." }`
    if rest.starts_with("@{") {
        let end = find_closing_delimiter(rest, 2, "}")?;
        let inner = &rest[2..end];
        let mut label = None;
        let mut shape = NodeShape::Rect;
        for part in split_top_level_comma(inner) {
            if let Some((k, v)) = part.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                match key.as_str() {
                    "label" => label = Some(normalize_label_lines(val)),
                    "shape" => {
                        let sv = val.trim_matches('"').to_ascii_lowercase();
                        shape = match sv.as_str() {
                            "rounded" | "round" => NodeShape::Rounded,
                            "stadium" | "pill" => NodeShape::Stadium,
                            "diam" | "diamond" | "decision" => NodeShape::Diamond,
                            "cyl" | "cylinder" | "db" | "database" => NodeShape::Cylinder,
                            "circ" | "circle" => NodeShape::Circle,
                            "dbl-circ" | "double-circle" => NodeShape::DoubleCircle,
                            "hex" | "hexagon" => NodeShape::Hexagon,
                            "subproc" | "subroutine" => NodeShape::Subroutine,
                            _ => NodeShape::Rect,
                        };
                    }
                    _ => {}
                }
            }
        }
        return Some((label?, shape, pos + end + 1));
    }

    // Order matters: longest opener first!
    const SHAPES: &[(&str, &str, NodeShape)] = &[
        ("(((", ")))", NodeShape::DoubleCircle),
        ("((", "))", NodeShape::Circle),
        ("([", "])", NodeShape::Stadium),
        ("[(", ")]", NodeShape::Cylinder),
        ("[[", "]]", NodeShape::Subroutine),
        ("{{", "}}", NodeShape::Hexagon),
        ("[/", "/]", NodeShape::Rect),
        ("[\\", "\\]", NodeShape::Rect),
        ("[/", "\\]", NodeShape::Rect),
        ("[\\", "/]", NodeShape::Rect),
        ("[", "]", NodeShape::Rect),
        ("(", ")", NodeShape::Rounded),
        ("{", "}", NodeShape::Diamond),
        (">", "]", NodeShape::Asymmetric),
    ];

    for &(open, close, shape) in SHAPES {
        if rest.starts_with(open)
            && let Some(end) = find_closing_delimiter(rest, open.len(), close)
        {
            let inner = &rest[open.len()..end];
            let lines = normalize_label_lines(inner);
            return Some((lines, shape, pos + end + close.len()));
        }
    }
    None
}

/// Find the matching `close` delimiter starting at `start`, ignoring anything inside `"..."` quotes
/// and respecting nested brackets for single-char delimiters.
fn find_closing_delimiter(s: &str, start: usize, close: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let close_bytes = close.as_bytes();
    let mut i = start;
    let mut in_quote = false;
    let mut nested = 0i32;

    let open_char = match close {
        "]" => Some(b'['),
        ")" => Some(b'('),
        "}" => Some(b'{'),
        _ => None,
    };

    while i + close_bytes.len() <= bytes.len() {
        if bytes[i] == b'"' {
            in_quote = !in_quote;
            i += 1;
            continue;
        }
        if !in_quote {
            if let Some(oc) = open_char
                && bytes[i] == oc
            {
                nested += 1;
                i += 1;
                continue;
            }
            if &bytes[i..i + close_bytes.len()] == close_bytes {
                if nested > 0 && close_bytes.len() == 1 {
                    nested -= 1;
                    i += 1;
                    continue;
                }
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn split_top_level_comma(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quote = false;
    let mut start = 0;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'"' => in_quote = !in_quote,
            b',' if !in_quote => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// Parse Mermaid flowchart edge operators including inline labels (`-- text -->`, `-. text .->`,
/// `== text ==>`) and pipe labels (`-->|text|`).
fn parse_edge_operator(s: &str, pos: usize) -> Option<(ParsedEdgeOp, usize)> {
    let rest = &s[pos..];

    // 1. Inline-labeled forms: `-- label -->`, `-- label ---`, `-. label .->`, `== label ==>`
    if rest.starts_with("-. ") || rest.starts_with("-.\t") {
        for &(end_tok, arrow) in &[(".->", EdgeArrowKind::Arrow), (".-", EdgeArrowKind::None)] {
            if let Some(idx) = rest[2..].find(end_tok) {
                let label = rest[2..2 + idx].trim();
                let next_pos = pos + 2 + idx + end_tok.len();
                return Some((
                    ParsedEdgeOp {
                        line_style: EdgeLineStyle::Dashed,
                        arrow,
                        label: (!label.is_empty()).then(|| normalize_label_lines(label).join(" ")),
                    },
                    next_pos,
                ));
            }
        }
    }
    if rest.starts_with("== ") || rest.starts_with("==\t") {
        for &(end_tok, arrow) in &[("==>", EdgeArrowKind::Arrow), ("===", EdgeArrowKind::None)] {
            if let Some(idx) = rest[2..].find(end_tok) {
                let label = rest[2..2 + idx].trim();
                let next_pos = pos + 2 + idx + end_tok.len();
                return Some((
                    ParsedEdgeOp {
                        line_style: EdgeLineStyle::Thick,
                        arrow,
                        label: (!label.is_empty()).then(|| normalize_label_lines(label).join(" ")),
                    },
                    next_pos,
                ));
            }
        }
    }
    if rest.starts_with("-- ") || rest.starts_with("--\t") {
        // Ensure we don't accidentally match `-- ` followed by another node without closing `-->` / `---`.
        for &(end_tok, arrow) in &[
            ("-->", EdgeArrowKind::Arrow),
            ("--x", EdgeArrowKind::Cross),
            ("--o", EdgeArrowKind::Circle),
            ("---", EdgeArrowKind::None),
        ] {
            if let Some(idx) = rest[2..].find(end_tok) {
                let candidate = rest[2..2 + idx].trim();
                if !candidate.contains("-->") && !candidate.contains("---") {
                    let next_pos = pos + 2 + idx + end_tok.len();
                    return Some((
                        ParsedEdgeOp {
                            line_style: EdgeLineStyle::Solid,
                            arrow,
                            label: (!candidate.is_empty())
                                .then(|| normalize_label_lines(candidate).join(" ")),
                        },
                        next_pos,
                    ));
                }
            }
        }
    }

    // 2. Standard edge tokens (variable length dashes/equals supported).
    let (line_style, arrow, tok_len) = match_edge_token(rest)?;
    let mut cur = pos + tok_len;

    // Optional pipe label: `-->|label|` or `--> |label|`
    let mut probe = cur;
    skip_ws(s, &mut probe);
    let mut label = None;
    if s[probe..].starts_with('|')
        && let Some(end_pipe) = find_closing_delimiter(&s[probe..], 1, "|")
    {
        let raw_lbl = &s[probe + 1..probe + end_pipe];
        let norm = normalize_label_lines(raw_lbl).join(" ");
        if !norm.is_empty() {
            label = Some(norm);
        }
        cur = probe + end_pipe + 1;
    }

    Some((
        ParsedEdgeOp {
            line_style,
            arrow,
            label,
        },
        cur,
    ))
}

fn match_edge_token(rest: &str) -> Option<(EdgeLineStyle, EdgeArrowKind, usize)> {
    // Invisible link `~~~`
    if rest.starts_with("~~~") {
        let len = rest.bytes().take_while(|&b| b == b'~').count();
        return Some((EdgeLineStyle::Invisible, EdgeArrowKind::None, len));
    }

    // Bidirectional arrows: `<-->`, `<-.->`, `<==>`
    if rest.starts_with('<') {
        let inner = &rest[1..];
        if inner.starts_with("-.") {
            let mut i = 1;
            let bytes = inner.as_bytes();
            while i < bytes.len() && (bytes[i] == b'.' || bytes[i] == b'-') {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'>' {
                return Some((EdgeLineStyle::Dashed, EdgeArrowKind::Bidirectional, 1 + i + 1));
            }
        }
        if inner.starts_with("--") {
            let dashes = inner.bytes().take_while(|&b| b == b'-').count();
            if inner.as_bytes().get(dashes) == Some(&b'>') {
                return Some((
                    EdgeLineStyle::Solid,
                    EdgeArrowKind::Bidirectional,
                    1 + dashes + 1,
                ));
            }
        }
        if inner.starts_with("==") {
            let eqs = inner.bytes().take_while(|&b| b == b'=').count();
            if inner.as_bytes().get(eqs) == Some(&b'>') {
                return Some((
                    EdgeLineStyle::Thick,
                    EdgeArrowKind::Bidirectional,
                    1 + eqs + 1,
                ));
            }
        }
    }

    // Dashed: `-.->`, `-..->`, `-.-`
    if rest.starts_with("-.") {
        let bytes = rest.as_bytes();
        let mut i = 2;
        while i < bytes.len() && (bytes[i] == b'.' || bytes[i] == b'-') {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'>' {
            return Some((EdgeLineStyle::Dashed, EdgeArrowKind::Arrow, i + 1));
        }
        if i >= 3 {
            return Some((EdgeLineStyle::Dashed, EdgeArrowKind::None, i));
        }
    }

    // Thick: `==>`, `====>`, `===`
    if rest.starts_with("==") {
        let eqs = rest.bytes().take_while(|&b| b == b'=').count();
        if rest.as_bytes().get(eqs) == Some(&b'>') {
            return Some((EdgeLineStyle::Thick, EdgeArrowKind::Arrow, eqs + 1));
        }
        if eqs >= 3 {
            return Some((EdgeLineStyle::Thick, EdgeArrowKind::None, eqs));
        }
    }

    // Solid: `-->`, `---->`, `--x`, `--o`, `---`
    if rest.starts_with("--") {
        let dashes = rest.bytes().take_while(|&b| b == b'-').count();
        match rest.as_bytes().get(dashes) {
            Some(b'>') => return Some((EdgeLineStyle::Solid, EdgeArrowKind::Arrow, dashes + 1)),
            Some(b'x') => return Some((EdgeLineStyle::Solid, EdgeArrowKind::Cross, dashes + 1)),
            Some(b'o') => return Some((EdgeLineStyle::Solid, EdgeArrowKind::Circle, dashes + 1)),
            _ if dashes >= 3 => return Some((EdgeLineStyle::Solid, EdgeArrowKind::None, dashes)),
            _ => {}
        }
    }

    // Cross/circle bidirectional: `x--x`, `o--o`
    if rest.starts_with("x--") {
        let dashes = rest[1..].bytes().take_while(|&b| b == b'-').count();
        if rest.as_bytes().get(1 + dashes) == Some(&b'x') {
            return Some((EdgeLineStyle::Solid, EdgeArrowKind::Cross, 2 + dashes));
        }
    }
    if rest.starts_with("o--") {
        let dashes = rest[1..].bytes().take_while(|&b| b == b'-').count();
        if rest.as_bytes().get(1 + dashes) == Some(&b'o') {
            return Some((EdgeLineStyle::Solid, EdgeArrowKind::Circle, 2 + dashes));
        }
    }

    None
}

// -----------------------------------------------------------------------------
// State Diagram (parsed into FlowchartDiagram with StateStart / StateEnd shapes)
// -----------------------------------------------------------------------------

fn parse_state_diagram(lines: &[String]) -> Option<FlowchartDiagram> {
    let mut builder = FlowBuilder::new(FlowDirection::TopDown, true);
    let mut start_counter = 0usize;
    let mut end_counter = 0usize;
    let mut in_note = false;

    for raw_line in &lines[1..] {
        let trimmed = raw_line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if in_note {
            if lower == "end note" {
                in_note = false;
            }
            continue;
        }
        if lower.starts_with("note ") {
            if !trimmed.contains(':') {
                in_note = true;
            }
            continue;
        }
        if lower.starts_with("direction ") {
            if let Some(dir) = trimmed["direction".len()..]
                .trim()
                .split_whitespace()
                .next()
                .and_then(FlowDirection::from_token)
            {
                builder.direction = dir;
            }
            continue;
        }
        if trimmed == "}" {
            builder.subgraph_stack.pop();
            continue;
        }
        if lower.starts_with("state ") && trimmed.ends_with('{') {
            let inner = trimmed["state".len()..trimmed.len() - 1].trim();
            let title = normalize_label_lines(inner).join(" ");
            let sg_idx = builder.subgraphs.len();
            let parent = builder.subgraph_stack.last().copied();
            builder.subgraphs.push(FlowSubgraph {
                id: format!("state_sg_{sg_idx}"),
                title,
                parent,
            });
            builder.subgraph_stack.push(sg_idx);
            continue;
        }
        // `state "Display label" as ID`
        if lower.starts_with("state ")
            && let Some(as_pos) = lower.rfind(" as ")
        {
            let label_part = trimmed["state".len()..as_pos].trim();
            let id_part = trimmed[as_pos + 4..].trim();
            if !id_part.is_empty() {
                builder.upsert_node(
                    id_part,
                    Some(normalize_label_lines(label_part)),
                    Some(NodeShape::Rounded),
                );
            }
            continue;
        }
        // Transition: `A --> B` or `A --> B : label`
        if let Some(arrow_pos) = trimmed.find("-->") {
            let lhs = trimmed[..arrow_pos].trim();
            let rhs_full = trimmed[arrow_pos + 3..].trim();
            let (rhs, label) = if let Some((target, lbl)) = rhs_full.split_once(':') {
                let norm = normalize_label_lines(lbl).join(" ");
                (target.trim(), (!norm.is_empty()).then_some(norm))
            } else {
                (rhs_full, None)
            };
            if lhs.is_empty() || rhs.is_empty() {
                continue;
            }
            let from = if lhs == "[*]" {
                let id = format!("__state_start_{start_counter}");
                start_counter += 1;
                builder.upsert_node(&id, Some(vec![String::new()]), Some(NodeShape::StateStart))
            } else {
                builder.upsert_node(lhs, None, Some(NodeShape::Rounded))
            };
            let to = if rhs == "[*]" {
                let id = format!("__state_end_{end_counter}");
                end_counter += 1;
                builder.upsert_node(&id, Some(vec![String::new()]), Some(NodeShape::StateEnd))
            } else {
                builder.upsert_node(rhs, None, Some(NodeShape::Rounded))
            };
            builder.edges.push(FlowEdge {
                from,
                to,
                label,
                line_style: EdgeLineStyle::Solid,
                arrow: EdgeArrowKind::Arrow,
            });
            continue;
        }
        // `StateId : description`
        if let Some((id, desc)) = trimmed.split_once(':') {
            let id = id.trim();
            let desc = desc.trim();
            if !id.is_empty() && !id.contains(' ') && !desc.is_empty() {
                let mut lines = vec![id.to_string()];
                lines.extend(normalize_label_lines(desc));
                builder.upsert_node(id, Some(lines), Some(NodeShape::Rounded));
            }
        }
    }

    builder.finish()
}

// -----------------------------------------------------------------------------
// Flowchart Layered Layout Engine (Sugiyama-style)
// -----------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct LayoutNode {
    pub index: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub wrapped_lines: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct LayoutEdge {
    pub edge_index: usize,
    pub points: Vec<(f32, f32)>,
    pub arrow_tip: Option<(f32, f32)>,
    pub arrow_from: Option<(f32, f32)>,
    pub start_tip: Option<(f32, f32)>,
    pub start_from: Option<(f32, f32)>,
    pub label_pos: Option<(f32, f32)>,
}

#[derive(Clone, Debug)]
pub struct LayoutSubgraph {
    pub index: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Debug)]
pub struct FlowchartLayout {
    pub width: f32,
    pub height: f32,
    pub nodes: Vec<LayoutNode>,
    pub edges: Vec<LayoutEdge>,
    pub subgraphs: Vec<LayoutSubgraph>,
}

pub fn layout_flowchart(diagram: &FlowchartDiagram, font_px: f32) -> FlowchartLayout {
    let n = diagram.nodes.len();
    let max_line_em = 26.0f32;
    let line_h = (font_px * 1.42).max(17.0);

    // 1. Measure intrinsic size of each node.
    let mut wrapped: Vec<Vec<String>> = Vec::with_capacity(n);
    let mut sizes: Vec<(f32, f32)> = Vec::with_capacity(n);

    for node in &diagram.nodes {
        match node.shape {
            NodeShape::StateStart | NodeShape::StateEnd => {
                wrapped.push(Vec::new());
                sizes.push((22.0, 22.0));
            }
            _ => {
                let lines = wrap_lines_to_em(&node.lines, max_line_em);
                let max_em = lines
                    .iter()
                    .map(|l| estimate_text_em(l))
                    .fold(3.0f32, f32::max);
                let text_w = max_em * font_px;
                let text_h = lines.len().max(1) as f32 * line_h;
                let (w, h) = match node.shape {
                    NodeShape::Diamond => {
                        let w = (text_w + 48.0).clamp(96.0, 260.0);
                        let h = (text_h + 36.0).clamp(64.0, 140.0);
                        (w, h)
                    }
                    NodeShape::Circle | NodeShape::DoubleCircle => {
                        let d = (text_w.max(text_h) + 28.0).clamp(52.0, 140.0);
                        (d, d)
                    }
                    NodeShape::Cylinder => {
                        let w = (text_w + 34.0).clamp(84.0, 320.0);
                        let h = (text_h + 32.0).max(52.0);
                        (w, h)
                    }
                    NodeShape::Hexagon => {
                        let w = (text_w + 44.0).clamp(92.0, 320.0);
                        let h = (text_h + 22.0).max(44.0);
                        (w, h)
                    }
                    _ => {
                        let w = (text_w + 32.0).clamp(76.0, 336.0);
                        let h = (text_h + 20.0).max(42.0);
                        (w, h)
                    }
                };
                wrapped.push(lines);
                sizes.push((w, h));
            }
        }
    }

    // 2. Break cycles (DFS back-edge detection) so layer assignment always terminates.
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (ei, e) in diagram.edges.iter().enumerate() {
        if e.from < n && e.to < n {
            adj[e.from].push(ei);
        }
    }
    let mut state = vec![0u8; n]; // 0 = unvisited, 1 = visiting, 2 = done
    let mut back_edges: HashSet<usize> = HashSet::new();
    for start in 0..n {
        if state[start] != 0 {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        state[start] = 1;
        while let Some((u, next_ix)) = stack.pop() {
            if next_ix < adj[u].len() {
                stack.push((u, next_ix + 1));
                let ei = adj[u][next_ix];
                let v = diagram.edges[ei].to;
                if v == u || state[v] == 1 {
                    back_edges.insert(ei);
                } else if state[v] == 0 {
                    state[v] = 1;
                    stack.push((v, 0));
                }
            } else {
                state[u] = 2;
            }
        }
    }

    // 3. Longest-path layer assignment on the DAG.
    let mut indeg = vec![0usize; n];
    let mut dag_out: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (ei, e) in diagram.edges.iter().enumerate() {
        if !back_edges.contains(&ei) && e.from < n && e.to < n {
            dag_out[e.from].push(e.to);
            indeg[e.to] += 1;
        }
    }
    let mut queue: Vec<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut layer = vec![0usize; n];
    let mut qi = 0;
    while qi < queue.len() {
        let u = queue[qi];
        qi += 1;
        for &v in &dag_out[u] {
            if layer[v] < layer[u] + 1 {
                layer[v] = layer[u] + 1;
            }
            indeg[v] = indeg[v].saturating_sub(1);
            if indeg[v] == 0 {
                queue.push(v);
            }
        }
    }

    let max_layer = layer.iter().copied().max().unwrap_or(0);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); max_layer + 1];
    for i in 0..n {
        layers[layer[i]].push(i);
    }

    // 4. Crossing reduction (2 passes of barycenter ordering).
    let mut dag_in: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (ei, e) in diagram.edges.iter().enumerate() {
        if !back_edges.contains(&ei) && e.from < n && e.to < n {
            dag_in[e.to].push(e.from);
        }
    }
    for _ in 0..2 {
        let mut order_in_layer = vec![0usize; n];
        for l in &layers {
            for (pos, &u) in l.iter().enumerate() {
                order_in_layer[u] = pos;
            }
        }
        for li in 1..layers.len() {
            layers[li].sort_by(|&a, &b| {
                let ba = barycenter(&dag_in[a], &order_in_layer, a);
                let bb = barycenter(&dag_in[b], &order_in_layer, b);
                ba.partial_cmp(&bb)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.cmp(&b))
            });
            for (pos, &u) in layers[li].iter().enumerate() {
                order_in_layer[u] = pos;
            }
        }
    }

    // Check whether any edge between adjacent layers carries a label (widen gap accordingly).
    let mut gap_extra = vec![0.0f32; max_layer + 1];
    for e in &diagram.edges {
        if let Some(ref lbl) = e.label {
            let l_from = layer[e.from];
            let l_to = layer[e.to];
            if l_to == l_from + 1 {
                let needed = if diagram.direction.is_horizontal() {
                    (estimate_text_em(lbl) * (font_px * 0.85) + 28.0).clamp(0.0, 110.0)
                } else {
                    18.0
                };
                if gap_extra[l_from] < needed {
                    gap_extra[l_from] = needed;
                }
            }
        }
    }

    // 5. Coordinate assignment.
    let horizontal = diagram.direction.is_horizontal();
    let base_layer_gap = if horizontal { 54.0 } else { 48.0 };
    let sibling_gap = if horizontal { 22.0 } else { 26.0 };
    let pad_x = 24.0f32;
    let pad_y = if diagram.subgraphs.is_empty() {
        22.0
    } else {
        36.0
    };

    let mut coords = vec![(0.0f32, 0.0f32); n];
    let total_w: f32;
    let total_h: f32;

    if horizontal {
        // Columns = layers, stacked vertically within each column.
        let col_widths: Vec<f32> = layers
            .iter()
            .map(|col| col.iter().map(|&i| sizes[i].0).fold(0.0f32, f32::max))
            .collect();
        let col_heights: Vec<f32> = layers
            .iter()
            .map(|col| {
                let sum: f32 = col.iter().map(|&i| sizes[i].1).sum();
                sum + sibling_gap * col.len().saturating_sub(1) as f32
            })
            .collect();
        let max_col_h = col_heights.iter().copied().fold(0.0f32, f32::max);

        let mut x = pad_x;
        for (li, col) in layers.iter().enumerate() {
            let cw = col_widths[li];
            let ch = col_heights[li];
            let mut y = pad_y + (max_col_h - ch) * 0.5;
            for &ni in col {
                let (nw, nh) = sizes[ni];
                coords[ni] = (x + (cw - nw) * 0.5, y);
                y += nh + sibling_gap;
            }
            x += cw + base_layer_gap + gap_extra[li];
        }
        total_w = (x - base_layer_gap - gap_extra.last().copied().unwrap_or(0.0) + pad_x).max(160.0);
        total_h = (max_col_h + pad_y * 2.0).max(88.0);

        if diagram.direction == FlowDirection::RightLeft {
            for i in 0..n {
                coords[i].0 = total_w - coords[i].0 - sizes[i].0;
            }
        }
    } else {
        // Rows = layers, laid out horizontally within each row.
        let row_heights: Vec<f32> = layers
            .iter()
            .map(|row| row.iter().map(|&i| sizes[i].1).fold(0.0f32, f32::max))
            .collect();
        let row_widths: Vec<f32> = layers
            .iter()
            .map(|row| {
                let sum: f32 = row.iter().map(|&i| sizes[i].0).sum();
                sum + sibling_gap * row.len().saturating_sub(1) as f32
            })
            .collect();
        let max_row_w = row_widths.iter().copied().fold(0.0f32, f32::max);

        let mut y = pad_y;
        for (li, row) in layers.iter().enumerate() {
            let rh = row_heights[li];
            let rw = row_widths[li];
            let mut x = pad_x + (max_row_w - rw) * 0.5;
            for &ni in row {
                let (nw, nh) = sizes[ni];
                coords[ni] = (x, y + (rh - nh) * 0.5);
                x += nw + sibling_gap;
            }
            y += rh + base_layer_gap + gap_extra[li];
        }
        total_w = (max_row_w + pad_x * 2.0).max(160.0);
        total_h = (y - base_layer_gap - gap_extra.last().copied().unwrap_or(0.0) + pad_y).max(88.0);

        if diagram.direction == FlowDirection::BottomUp {
            for i in 0..n {
                coords[i].1 = total_h - coords[i].1 - sizes[i].1;
            }
        }
    }

    let layout_nodes: Vec<LayoutNode> = (0..n)
        .map(|i| LayoutNode {
            index: i,
            x: coords[i].0,
            y: coords[i].1,
            w: sizes[i].0,
            h: sizes[i].1,
            wrapped_lines: wrapped[i].clone(),
        })
        .collect();

    // 6. Compute subgraph bounding boxes around member nodes (bottom-up for nesting).
    let mut layout_subgraphs = Vec::new();
    for sg_idx in 0..diagram.subgraphs.len() {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for node in &layout_nodes {
            if is_in_subgraph(&diagram.nodes[node.index], sg_idx, &diagram.subgraphs) {
                min_x = min_x.min(node.x);
                min_y = min_y.min(node.y);
                max_x = max_x.max(node.x + node.w);
                max_y = max_y.max(node.y + node.h);
            }
        }
        if min_x.is_finite() {
            let sg_pad_x = 14.0;
            let sg_pad_top = 28.0;
            let sg_pad_bot = 14.0;
            layout_subgraphs.push(LayoutSubgraph {
                index: sg_idx,
                x: (min_x - sg_pad_x).max(4.0),
                y: (min_y - sg_pad_top).max(4.0),
                w: (max_x - min_x) + sg_pad_x * 2.0,
                h: (max_y - min_y) + sg_pad_top + sg_pad_bot,
            });
        }
    }

    // 7. Route edges smoothly between node anchors.
    let mut layout_edges = Vec::with_capacity(diagram.edges.len());
    let mut extra_w = total_w;
    let mut extra_h = total_h;

    for (ei, edge) in diagram.edges.iter().enumerate() {
        if edge.line_style == EdgeLineStyle::Invisible {
            continue;
        }
        let a = &layout_nodes[edge.from];
        let b = &layout_nodes[edge.to];
        let is_back = back_edges.contains(&ei);

        let points = route_edge(a, b, diagram.direction, is_back, ei, total_w, total_h);
        for &(px, py) in &points {
            if px + 18.0 > extra_w {
                extra_w = px + 18.0;
            }
            if py + 18.0 > extra_h {
                extra_h = py + 18.0;
            }
        }

        let (arrow_from, arrow_tip) = if points.len() >= 2
            && !matches!(edge.arrow, EdgeArrowKind::None)
        {
            (Some(points[points.len() - 2]), Some(points[points.len() - 1]))
        } else {
            (None, None)
        };
        let (start_from, start_tip) = if points.len() >= 2
            && matches!(edge.arrow, EdgeArrowKind::Bidirectional)
        {
            (Some(points[1]), Some(points[0]))
        } else {
            (None, None)
        };
        let label_pos = edge.label.as_ref().map(|_| polyline_midpoint(&points));

        layout_edges.push(LayoutEdge {
            edge_index: ei,
            points,
            arrow_tip,
            arrow_from,
            start_tip,
            start_from,
            label_pos,
        });
    }

    FlowchartLayout {
        width: extra_w,
        height: extra_h,
        nodes: layout_nodes,
        edges: layout_edges,
        subgraphs: layout_subgraphs,
    }
}

fn barycenter(preds: &[usize], order: &[usize], fallback: usize) -> f32 {
    if preds.is_empty() {
        return fallback as f32;
    }
    let sum: usize = preds.iter().map(|&p| order[p]).sum();
    sum as f32 / preds.len() as f32
}

fn is_in_subgraph(node: &FlowNode, target_sg: usize, subgraphs: &[FlowSubgraph]) -> bool {
    let mut cur = node.subgraph;
    while let Some(sg) = cur {
        if sg == target_sg {
            return true;
        }
        cur = subgraphs.get(sg).and_then(|s| s.parent);
    }
    false
}

fn route_edge(
    a: &LayoutNode,
    b: &LayoutNode,
    direction: FlowDirection,
    is_back: bool,
    edge_ix: usize,
    total_w: f32,
    total_h: f32,
) -> Vec<(f32, f32)> {
    let acx = a.x + a.w * 0.5;
    let acy = a.y + a.h * 0.5;
    let bcx = b.x + b.w * 0.5;
    let bcy = b.y + b.h * 0.5;

    // Self-loop
    if a.index == b.index {
        let x1 = a.x + a.w;
        let y1 = a.y + a.h * 0.35;
        let x2 = a.x + a.w;
        let y2 = a.y + a.h * 0.72;
        return sample_cubic((x1, y1), (x1 + 34.0, y1 - 14.0), (x2 + 34.0, y2 + 14.0), (x2, y2), 14);
    }

    // Back-edge (cycle): arc smoothly outside the diagram so it doesn't slice through boxes.
    if is_back {
        let offset = 22.0 + (edge_ix % 3) as f32 * 10.0;
        return if direction.is_horizontal() {
            let p0 = (acx, a.y + a.h);
            let p3 = (bcx, b.y + b.h);
            let bow_y = (total_h - 10.0).max(p0.1.max(p3.1) + offset);
            sample_cubic(p0, (p0.0, bow_y), (p3.0, bow_y), p3, 18)
        } else {
            let p0 = (a.x + a.w, acy);
            let p3 = (b.x + b.w, bcy);
            let bow_x = (total_w - 10.0).max(p0.0.max(p3.0) + offset);
            sample_cubic(p0, (bow_x, p0.1), (bow_x, p3.1), p3, 18)
        };
    }

    match direction {
        FlowDirection::LeftRight => {
            let p0 = (a.x + a.w, acy);
            let p3 = (b.x, bcy);
            if (p0.1 - p3.1).abs() < 1.5 && p3.0 > p0.0 {
                vec![p0, p3]
            } else {
                let dx = ((p3.0 - p0.0).abs() * 0.45).clamp(20.0, 90.0);
                sample_cubic(p0, (p0.0 + dx, p0.1), (p3.0 - dx, p3.1), p3, 16)
            }
        }
        FlowDirection::RightLeft => {
            let p0 = (a.x, acy);
            let p3 = (b.x + b.w, bcy);
            if (p0.1 - p3.1).abs() < 1.5 && p0.0 > p3.0 {
                vec![p0, p3]
            } else {
                let dx = ((p0.0 - p3.0).abs() * 0.45).clamp(20.0, 90.0);
                sample_cubic(p0, (p0.0 - dx, p0.1), (p3.0 + dx, p3.1), p3, 16)
            }
        }
        FlowDirection::TopDown => {
            let p0 = (acx, a.y + a.h);
            let p3 = (bcx, b.y);
            if (p0.0 - p3.0).abs() < 1.5 && p3.1 > p0.1 {
                vec![p0, p3]
            } else {
                let dy = ((p3.1 - p0.1).abs() * 0.45).clamp(18.0, 80.0);
                sample_cubic(p0, (p0.0, p0.1 + dy), (p3.0, p3.1 - dy), p3, 16)
            }
        }
        FlowDirection::BottomUp => {
            let p0 = (acx, a.y);
            let p3 = (bcx, b.y + b.h);
            if (p0.0 - p3.0).abs() < 1.5 && p0.1 > p3.1 {
                vec![p0, p3]
            } else {
                let dy = ((p0.1 - p3.1).abs() * 0.45).clamp(18.0, 80.0);
                sample_cubic(p0, (p0.0, p0.1 - dy), (p3.0, p3.1 + dy), p3, 16)
            }
        }
    }
}

fn sample_cubic(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    steps: usize,
) -> Vec<(f32, f32)> {
    let mut pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let u = 1.0 - t;
        let x = u * u * u * p0.0
            + 3.0 * u * u * t * p1.0
            + 3.0 * u * t * t * p2.0
            + t * t * t * p3.0;
        let y = u * u * u * p0.1
            + 3.0 * u * u * t * p1.1
            + 3.0 * u * t * t * p2.1
            + t * t * t * p3.1;
        pts.push((x, y));
    }
    pts
}

fn polyline_midpoint(pts: &[(f32, f32)]) -> (f32, f32) {
    if pts.is_empty() {
        return (0.0, 0.0);
    }
    if pts.len() == 1 {
        return pts[0];
    }
    let mut total = 0.0f32;
    for w in pts.windows(2) {
        total += ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt();
    }
    let half = total * 0.5;
    let mut acc = 0.0f32;
    for w in pts.windows(2) {
        let seg = ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt();
        if acc + seg >= half && seg > 1e-4 {
            let frac = (half - acc) / seg;
            return (
                w[0].0 + (w[1].0 - w[0].0) * frac,
                w[0].1 + (w[1].1 - w[0].1) * frac,
            );
        }
        acc += seg;
    }
    pts[pts.len() / 2]
}

// -----------------------------------------------------------------------------
// 2. Sequence Diagram
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct SeqParticipant {
    pub id: String,
    pub label: String,
    pub is_actor: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeqArrowStyle {
    SolidArrow,
    DashedArrow,
    SolidLine,
    DashedLine,
    SolidCross,
    DashedCross,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SeqItem {
    Message {
        from: usize,
        to: usize,
        label: String,
        style: SeqArrowStyle,
        number: Option<usize>,
    },
    Note {
        placement: SeqNotePlacement,
        text: String,
    },
    BlockStart {
        kind: String,
        label: String,
    },
    BlockDivider {
        kind: String,
        label: String,
    },
    BlockEnd,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeqNotePlacement {
    LeftOf(usize),
    RightOf(usize),
    Over(usize, usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SequenceDiagram {
    pub participants: Vec<SeqParticipant>,
    pub items: Vec<SeqItem>,
}

fn parse_sequence_diagram(lines: &[String]) -> Option<SequenceDiagram> {
    let mut participants: Vec<SeqParticipant> = Vec::new();
    let mut p_index: HashMap<String, usize> = HashMap::new();
    let mut items: Vec<SeqItem> = Vec::new();
    let mut autonumber = false;
    let mut msg_num = 0usize;

    let ensure_participant =
        |id: &str,
         alias: Option<&str>,
         is_actor: bool,
         participants: &mut Vec<SeqParticipant>,
         p_index: &mut HashMap<String, usize>|
         -> usize {
            if let Some(&idx) = p_index.get(id) {
                if let Some(a) = alias {
                    participants[idx].label = normalize_label_lines(a).join(" ");
                }
                if is_actor {
                    participants[idx].is_actor = true;
                }
                return idx;
            }
            let idx = participants.len();
            let label = alias
                .map(|a| normalize_label_lines(a).join(" "))
                .unwrap_or_else(|| id.to_string());
            participants.push(SeqParticipant {
                id: id.to_string(),
                label,
                is_actor,
            });
            p_index.insert(id.to_string(), idx);
            idx
        };

    for raw_line in &lines[1..] {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();

        if lower == "autonumber" {
            autonumber = true;
            continue;
        }
        if lower.starts_with("activate ")
            || lower.starts_with("deactivate ")
            || lower.starts_with("title ")
            || lower.starts_with("box ")
            || lower.starts_with("link ")
            || lower.starts_with("links ")
        {
            continue;
        }

        if lower.starts_with("participant ") || lower.starts_with("actor ") {
            let is_actor = lower.starts_with("actor ");
            let rest = if is_actor {
                trimmed["actor".len()..].trim()
            } else {
                trimmed["participant".len()..].trim()
            };
            if let Some(as_pos) = rest.to_ascii_lowercase().find(" as ") {
                let id = rest[..as_pos].trim();
                let alias = rest[as_pos + 4..].trim();
                ensure_participant(id, Some(alias), is_actor, &mut participants, &mut p_index);
            } else if !rest.is_empty() {
                ensure_participant(rest, None, is_actor, &mut participants, &mut p_index);
            }
            continue;
        }

        // Control flow blocks
        let block_kw = ["loop", "alt", "opt", "par", "critical", "break", "rect"]
            .into_iter()
            .find(|kw| lower == *kw || lower.starts_with(&format!("{kw} ")));
        if let Some(kw) = block_kw {
            let label = trimmed[kw.len()..].trim().to_string();
            items.push(SeqItem::BlockStart {
                kind: kw.to_string(),
                label,
            });
            continue;
        }
        let divider_kw = ["else", "and", "option"]
            .into_iter()
            .find(|kw| lower == *kw || lower.starts_with(&format!("{kw} ")));
        if let Some(kw) = divider_kw {
            let label = trimmed[kw.len()..].trim().to_string();
            items.push(SeqItem::BlockDivider {
                kind: kw.to_string(),
                label,
            });
            continue;
        }
        if lower == "end" {
            items.push(SeqItem::BlockEnd);
            continue;
        }

        // Notes: `Note right of A: text`, `Note left of A: text`, `Note over A,B: text`
        if lower.starts_with("note ")
            && let Some((head, body)) = trimmed[5..].split_once(':')
        {
            let head_trim = head.trim();
            let head_lower = head_trim.to_ascii_lowercase();
            let text = normalize_label_lines(body).join("\n");
            let placement = if head_lower.starts_with("left of ") {
                let id = head_trim[8..].trim();
                let idx = ensure_participant(id, None, false, &mut participants, &mut p_index);
                Some(SeqNotePlacement::LeftOf(idx))
            } else if head_lower.starts_with("right of ") {
                let id = head_trim[9..].trim();
                let idx = ensure_participant(id, None, false, &mut participants, &mut p_index);
                Some(SeqNotePlacement::RightOf(idx))
            } else if head_lower.starts_with("over ") {
                let ids = head_trim[5..].trim();
                if let Some((a, b)) = ids.split_once(',') {
                    let ia = ensure_participant(
                        a.trim(),
                        None,
                        false,
                        &mut participants,
                        &mut p_index,
                    );
                    let ib = ensure_participant(
                        b.trim(),
                        None,
                        false,
                        &mut participants,
                        &mut p_index,
                    );
                    Some(SeqNotePlacement::Over(ia.min(ib), ia.max(ib)))
                } else {
                    let ia = ensure_participant(ids, None, false, &mut participants, &mut p_index);
                    Some(SeqNotePlacement::Over(ia, ia))
                }
            } else {
                None
            };
            if let Some(placement) = placement {
                items.push(SeqItem::Note { placement, text });
            }
            continue;
        }

        // Message: `A->>B: label`
        if let Some((from_id, to_id, style, label)) = parse_sequence_message(trimmed) {
            let from = ensure_participant(from_id, None, false, &mut participants, &mut p_index);
            let to = ensure_participant(to_id, None, false, &mut participants, &mut p_index);
            msg_num += 1;
            items.push(SeqItem::Message {
                from,
                to,
                label,
                style,
                number: autonumber.then_some(msg_num),
            });
        }
    }

    if participants.is_empty() {
        return None;
    }
    Some(SequenceDiagram {
        participants,
        items,
    })
}

fn parse_sequence_message(line: &str) -> Option<(&str, &str, SeqArrowStyle, String)> {
    // Longest arrows first.
    const ARROWS: &[(&str, SeqArrowStyle)] = &[
        ("-->>", SeqArrowStyle::DashedArrow),
        ("->>", SeqArrowStyle::SolidArrow),
        ("--x", SeqArrowStyle::DashedCross),
        ("-x", SeqArrowStyle::SolidCross),
        ("--)", SeqArrowStyle::DashedArrow),
        ("-)", SeqArrowStyle::SolidArrow),
        ("-->", SeqArrowStyle::DashedLine),
        ("->", SeqArrowStyle::SolidLine),
    ];

    let (head, raw_label) = match line.split_once(':') {
        Some((h, l)) => (h.trim(), l.trim()),
        None => (line.trim(), ""),
    };

    for &(tok, style) in ARROWS {
        if let Some(pos) = head.find(tok) {
            let from = head[..pos].trim();
            let to = head[pos + tok.len()..]
                .trim()
                .trim_start_matches(['+', '-'])
                .trim();
            if !from.is_empty() && !to.is_empty() {
                let label = if raw_label.is_empty() {
                    String::new()
                } else {
                    normalize_label_lines(raw_label).join("\n")
                };
                return Some((from, to, style, label));
            }
        }
    }
    None
}

// -----------------------------------------------------------------------------
// 3. Class Diagram
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct ClassEntity {
    pub name: String,
    pub annotation: Option<String>,
    pub members: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClassRelation {
    pub from: usize,
    pub to: usize,
    pub label: Option<String>,
    pub dashed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClassDiagram {
    pub classes: Vec<ClassEntity>,
    pub relations: Vec<ClassRelation>,
}

fn parse_class_diagram(lines: &[String]) -> Option<ClassDiagram> {
    let mut classes: Vec<ClassEntity> = Vec::new();
    let mut c_index: HashMap<String, usize> = HashMap::new();
    let mut relations: Vec<ClassRelation> = Vec::new();
    let mut current_class: Option<usize> = None;

    let ensure_class = |name: &str,
                        classes: &mut Vec<ClassEntity>,
                        c_index: &mut HashMap<String, usize>|
     -> usize {
        if let Some(&idx) = c_index.get(name) {
            return idx;
        }
        let idx = classes.len();
        classes.push(ClassEntity {
            name: name.to_string(),
            annotation: None,
            members: Vec::new(),
        });
        c_index.insert(name.to_string(), idx);
        idx
    };

    const REL_OPS: &[(&str, bool)] = &[
        ("<|..", true),
        ("..|>", true),
        ("<|--", false),
        ("--|>", false),
        ("*--", false),
        ("--*", false),
        ("o--", false),
        ("--o", false),
        ("<..", true),
        ("..>", true),
        ("<--", false),
        ("-->", false),
        ("..", true),
        ("--", false),
    ];

    for raw_line in &lines[1..] {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(ci) = current_class {
            if trimmed == "}" {
                current_class = None;
                continue;
            }
            if trimmed.starts_with("<<") && trimmed.ends_with(">>") {
                classes[ci].annotation = Some(trimmed.to_string());
            } else {
                classes[ci].members.push(trimmed.to_string());
            }
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("class ") {
            let opens_block = rest.ends_with('{');
            let body = rest.trim_end_matches('{').trim();
            let name = body
                .split(['[', ' ', '~'])
                .next()
                .unwrap_or("")
                .trim();
            if !name.is_empty() {
                let idx = ensure_class(name, &mut classes, &mut c_index);
                if opens_block {
                    current_class = Some(idx);
                }
            }
            continue;
        }

        // Relationship line: `A <|-- B : label`
        let (rel_head, rel_label) = match trimmed.split_once(':') {
            Some((h, l)) => (h.trim(), Some(l.trim().to_string())),
            None => (trimmed, None),
        };
        let mut matched_rel = false;
        for &(op, dashed) in REL_OPS {
            if let Some(pos) = rel_head.find(op) {
                let left = rel_head[..pos]
                    .trim()
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches('"');
                let right = rel_head[pos + op.len()..]
                    .trim()
                    .split_whitespace()
                    .last()
                    .unwrap_or("")
                    .trim_matches('"');
                if !left.is_empty() && !right.is_empty() {
                    let from = ensure_class(left, &mut classes, &mut c_index);
                    let to = ensure_class(right, &mut classes, &mut c_index);
                    relations.push(ClassRelation {
                        from,
                        to,
                        label: rel_label.clone().filter(|s| !s.is_empty()),
                        dashed,
                    });
                    matched_rel = true;
                    break;
                }
            }
        }
        if matched_rel {
            continue;
        }

        // Member shorthand: `ClassName : +method()`
        if let Some((cls, member)) = trimmed.split_once(':') {
            let cls = cls.trim();
            let member = member.trim();
            if !cls.is_empty() && !cls.contains(' ') && !member.is_empty() {
                let idx = ensure_class(cls, &mut classes, &mut c_index);
                classes[idx].members.push(member.to_string());
            }
        }
    }

    if classes.is_empty() {
        return None;
    }
    Some(ClassDiagram { classes, relations })
}

/// Project a [`ClassDiagram`] onto [`FlowchartDiagram`] for clean layered layout.
pub fn class_to_flowchart(cls: &ClassDiagram) -> FlowchartDiagram {
    let nodes = cls
        .classes
        .iter()
        .map(|c| {
            let mut lines = Vec::new();
            if let Some(ref ann) = c.annotation {
                lines.push(ann.clone());
            }
            lines.push(c.name.clone());
            lines.extend(c.members.iter().take(8).cloned());
            if c.members.len() > 8 {
                lines.push(format!("… (+{} more)", c.members.len() - 8));
            }
            FlowNode {
                id: c.name.clone(),
                lines,
                shape: NodeShape::Rect,
                style: NodeStyle::default(),
                explicit_label: true,
                subgraph: None,
            }
        })
        .collect();
    let edges = cls
        .relations
        .iter()
        .map(|r| FlowEdge {
            from: r.from,
            to: r.to,
            label: r.label.clone(),
            line_style: if r.dashed {
                EdgeLineStyle::Dashed
            } else {
                EdgeLineStyle::Solid
            },
            arrow: EdgeArrowKind::Arrow,
        })
        .collect();
    FlowchartDiagram {
        direction: FlowDirection::TopDown,
        is_state_diagram: false,
        nodes,
        edges,
        subgraphs: Vec::new(),
    }
}

// -----------------------------------------------------------------------------
// 4. ER Diagram
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct ErEntity {
    pub name: String,
    pub attributes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ErRelation {
    pub from: usize,
    pub to: usize,
    pub cardinality: String,
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ErDiagram {
    pub entities: Vec<ErEntity>,
    pub relations: Vec<ErRelation>,
}

fn parse_er_diagram(lines: &[String]) -> Option<ErDiagram> {
    let mut entities: Vec<ErEntity> = Vec::new();
    let mut e_index: HashMap<String, usize> = HashMap::new();
    let mut relations: Vec<ErRelation> = Vec::new();
    let mut current_entity: Option<usize> = None;

    let ensure_entity = |name: &str,
                         entities: &mut Vec<ErEntity>,
                         e_index: &mut HashMap<String, usize>|
     -> usize {
        if let Some(&idx) = e_index.get(name) {
            return idx;
        }
        let idx = entities.len();
        entities.push(ErEntity {
            name: name.to_string(),
            attributes: Vec::new(),
        });
        e_index.insert(name.to_string(), idx);
        idx
    };

    for raw_line in &lines[1..] {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(ei) = current_entity {
            if trimmed == "}" {
                current_entity = None;
            } else {
                entities[ei].attributes.push(trimmed.to_string());
            }
            continue;
        }
        if trimmed.ends_with('{') {
            let name = trimmed.trim_end_matches('{').trim().trim_matches('"');
            if !name.is_empty() {
                let idx = ensure_entity(name, &mut entities, &mut e_index);
                current_entity = Some(idx);
            }
            continue;
        }
        // Relationship: `CUSTOMER ||--o{ ORDER : places`
        if let Some((head, raw_label)) = trimmed.split_once(':') {
            let parts: Vec<&str> = head.split_whitespace().collect();
            if parts.len() >= 3 {
                let lhs = parts[0].trim_matches('"');
                let op = parts[1];
                let rhs = parts[2].trim_matches('"');
                if op.contains("--") || op.contains("..") {
                    let from = ensure_entity(lhs, &mut entities, &mut e_index);
                    let to = ensure_entity(rhs, &mut entities, &mut e_index);
                    let label = normalize_label_lines(raw_label).join(" ");
                    relations.push(ErRelation {
                        from,
                        to,
                        cardinality: op.to_string(),
                        label: (!label.is_empty()).then_some(label),
                    });
                }
            }
        }
    }

    if entities.is_empty() {
        return None;
    }
    Some(ErDiagram {
        entities,
        relations,
    })
}

/// Project an [`ErDiagram`] onto [`FlowchartDiagram`] for clean layered layout.
pub fn er_to_flowchart(er: &ErDiagram) -> FlowchartDiagram {
    let nodes = er
        .entities
        .iter()
        .map(|e| {
            let mut lines = vec![e.name.clone()];
            lines.extend(e.attributes.iter().take(8).cloned());
            if e.attributes.len() > 8 {
                lines.push(format!("… (+{} more)", e.attributes.len() - 8));
            }
            FlowNode {
                id: e.name.clone(),
                lines,
                shape: NodeShape::Rect,
                style: NodeStyle::default(),
                explicit_label: true,
                subgraph: None,
            }
        })
        .collect();
    let edges = er
        .relations
        .iter()
        .map(|r| {
            let lbl = match &r.label {
                Some(l) => Some(format!("{l} ({})", r.cardinality)),
                None => Some(r.cardinality.clone()),
            };
            FlowEdge {
                from: r.from,
                to: r.to,
                label: lbl,
                line_style: if r.cardinality.contains("..") {
                    EdgeLineStyle::Dashed
                } else {
                    EdgeLineStyle::Solid
                },
                arrow: EdgeArrowKind::None,
            }
        })
        .collect();
    FlowchartDiagram {
        direction: FlowDirection::LeftRight,
        is_state_diagram: false,
        nodes,
        edges,
        subgraphs: Vec::new(),
    }
}

// -----------------------------------------------------------------------------
// 5. Pie Diagram
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct PieSlice {
    pub label: String,
    pub value: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PieDiagram {
    pub title: String,
    pub slices: Vec<PieSlice>,
}

fn parse_pie_diagram(lines: &[String]) -> Option<PieDiagram> {
    let mut title = String::new();
    let first = lines.first()?.trim();
    if let Some(tpos) = first.to_ascii_lowercase().find("title ") {
        title = first[tpos + 6..].trim().to_string();
    }

    let mut slices = Vec::new();
    for raw_line in &lines[1..] {
        let trimmed = raw_line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("title ") {
            title = trimmed[6..].trim().to_string();
            continue;
        }
        if let Some((lhs, rhs)) = trimmed.rsplit_once(':')
            && let Ok(val) = rhs.trim().parse::<f64>()
            && val.is_finite()
            && val > 0.0
        {
            let label = normalize_label_lines(lhs).join(" ");
            if !label.is_empty() {
                slices.push(PieSlice { label, value: val });
            }
        }
    }

    if slices.is_empty() {
        return None;
    }
    Some(PieDiagram { title, slices })
}

// -----------------------------------------------------------------------------
// 6. Mindmap Diagram
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct MindmapNode {
    pub label: String,
    pub children: Vec<MindmapNode>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MindmapDiagram {
    pub root: MindmapNode,
}

fn parse_mindmap_diagram(lines: &[String]) -> Option<MindmapDiagram> {
    let mut items: Vec<(usize, String)> = Vec::new();
    for raw_line in &lines[1..] {
        let indent = raw_line
            .chars()
            .take_while(|c| c.is_whitespace())
            .map(|c| if c == '\t' { 4 } else { 1 })
            .sum::<usize>();
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with("::icon(") || trimmed.starts_with(":::") {
            continue;
        }
        let label = strip_mindmap_shape(trimmed);
        if !label.is_empty() {
            items.push((indent, label));
        }
    }
    if items.is_empty() {
        return None;
    }

    fn build_tree(items: &[(usize, String)], idx: &mut usize) -> MindmapNode {
        let (indent, ref label) = items[*idx];
        *idx += 1;
        let mut children = Vec::new();
        while *idx < items.len() && items[*idx].0 > indent {
            children.push(build_tree(items, idx));
        }
        MindmapNode {
            label: label.clone(),
            children,
        }
    }

    let mut idx = 0;
    let root = build_tree(&items, &mut idx);
    Some(MindmapDiagram { root })
}

fn strip_mindmap_shape(raw: &str) -> String {
    let mut s = raw.trim();
    // Strip optional `root((...))` prefix before shape delimiters.
    if let Some(pos) = s.find(['(', '[', '{', ')'])
        && pos > 0
        && s[..pos].chars().all(|c| c.is_alphanumeric() || c == '_')
    {
        let tail = &s[pos..];
        if tail.starts_with("((")
            || tail.starts_with('(')
            || tail.starts_with('[')
            || tail.starts_with("{{")
            || tail.starts_with("))")
        {
            s = tail;
        }
    }
    const WRAPS: &[(&str, &str)] = &[
        ("((", "))"),
        ("))", "(("),
        ("{{", "}}"),
        ("(", ")"),
        ("[", "]"),
    ];
    for &(open, close) in WRAPS {
        if s.starts_with(open) && s.ends_with(close) && s.len() > open.len() + close.len() {
            s = &s[open.len()..s.len() - close.len()];
            break;
        }
    }
    normalize_label_lines(s).join(" ")
}

// -----------------------------------------------------------------------------
// 7. Timeline Diagram
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct TimelinePeriod {
    pub section: Option<String>,
    pub label: String,
    pub events: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TimelineDiagram {
    pub title: String,
    pub periods: Vec<TimelinePeriod>,
}

fn parse_timeline_diagram(lines: &[String]) -> Option<TimelineDiagram> {
    let mut title = String::new();
    let mut current_section: Option<String> = None;
    let mut periods: Vec<TimelinePeriod> = Vec::new();

    for raw_line in &lines[1..] {
        let trimmed = raw_line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("title ") {
            title = trimmed[6..].trim().to_string();
            continue;
        }
        if lower.starts_with("section ") {
            current_section = Some(trimmed[8..].trim().to_string());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(':') {
            if let Some(last) = periods.last_mut() {
                for ev in rest.split(':') {
                    let ev = normalize_label_lines(ev).join(" ");
                    if !ev.is_empty() {
                        last.events.push(ev);
                    }
                }
            }
            continue;
        }
        let mut parts = trimmed.split(':');
        if let Some(period_lbl) = parts.next() {
            let label = normalize_label_lines(period_lbl).join(" ");
            if !label.is_empty() {
                let events: Vec<String> = parts
                    .map(|p| normalize_label_lines(p).join(" "))
                    .filter(|s| !s.is_empty())
                    .collect();
                periods.push(TimelinePeriod {
                    section: current_section.clone(),
                    label,
                    events,
                });
            }
        }
    }

    if periods.is_empty() {
        return None;
    }
    Some(TimelineDiagram { title, periods })
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cjk_flowchart_lr_with_br_and_quotes() {
        let src = r#"flowchart LR
    A["1. 多源信号采集<br/>(HF / GitHub / X / 竞品Sitemap / Trends)"] --> B["2. AI 提词与跨源归一化<br/>(抽取实体词 + 去重 + 合并别名)"]
    B --> C["3. 搜索需求与竞争度验证<br/>(Google下拉词 / Trends斜率 / SERP难度)"]
    C --> D["4. 机会打分与分级推送<br/>(飞书/TG实时告警 + 看板决策)"]"#;

        let Some(MermaidDiagram::Flowchart(flow)) = parse_mermaid(src) else {
            panic!("expected flowchart");
        };
        assert_eq!(flow.direction, FlowDirection::LeftRight);
        assert_eq!(flow.nodes.len(), 4);
        assert_eq!(flow.edges.len(), 3);
        assert_eq!(
            flow.nodes[0].lines,
            vec![
                "1. 多源信号采集",
                "(HF / GitHub / X / 竞品Sitemap / Trends)"
            ]
        );
        assert_eq!(
            flow.nodes[3].lines,
            vec![
                "4. 机会打分与分级推送",
                "(飞书/TG实时告警 + 看板决策)"
            ]
        );

        let layout = layout_flowchart(&flow, 12.5);
        assert_eq!(layout.nodes.len(), 4);
        assert_eq!(layout.edges.len(), 3);
        // LR order: A.x < B.x < C.x < D.x
        for w in layout.nodes.windows(2) {
            assert!(w[0].x + w[0].w < w[1].x, "expected left-to-right spacing");
        }
    }

    #[test]
    fn parses_flowchart_shapes_labels_subgraphs_and_cycles() {
        let src = r#"graph TD
    subgraph Core["核心流程"]
        Start([开始]) --> Check{是否命中缓存?}
        Check -->|Yes| Hit[(Redis)]
        Check -.->|No| Miss[计算结果]
        Miss ==> Save[写入缓存]
        Save --> Check
    end
    classDef hi fill:#2563eb,stroke:#1d4ed8
    class Start hi"#;

        let Some(MermaidDiagram::Flowchart(flow)) = parse_mermaid(src) else {
            panic!("expected flowchart");
        };
        assert_eq!(flow.direction, FlowDirection::TopDown);
        assert_eq!(flow.subgraphs.len(), 1);
        assert_eq!(flow.subgraphs[0].title, "核心流程");
        assert_eq!(flow.nodes.len(), 5);
        assert_eq!(flow.nodes[0].shape, NodeShape::Stadium);
        assert_eq!(flow.nodes[0].style.fill, Some(0x2563eb));
        assert_eq!(flow.nodes[1].shape, NodeShape::Diamond);
        assert_eq!(flow.nodes[2].shape, NodeShape::Cylinder);
        assert_eq!(flow.edges[1].label.as_deref(), Some("Yes"));
        assert_eq!(flow.edges[2].line_style, EdgeLineStyle::Dashed);
        assert_eq!(flow.edges[3].line_style, EdgeLineStyle::Thick);

        let layout = layout_flowchart(&flow, 12.5);
        assert_eq!(layout.subgraphs.len(), 1);
        assert_eq!(layout.edges.len(), 5);
    }

    #[test]
    fn parses_sequence_diagram() {
        let src = r#"sequenceDiagram
    autonumber
    actor U as User
    participant A as API
    U->>A: POST /query
    Note right of A: Validate token
    alt cached
        A-->>U: 200 OK
    else miss
        A->>A: Compute
        A-->>U: 200 OK
    end"#;

        let Some(MermaidDiagram::Sequence(seq)) = parse_mermaid(src) else {
            panic!("expected sequence diagram");
        };
        assert_eq!(seq.participants.len(), 2);
        assert!(seq.participants[0].is_actor);
        assert_eq!(seq.participants[1].label, "API");
        assert!(seq.items.len() >= 6);
    }

    #[test]
    fn parses_state_class_er_pie_mindmap_and_timeline() {
        let state = parse_mermaid("stateDiagram-v2\n[*] --> Idle\nIdle --> Running : start\nRunning --> [*]");
        assert!(matches!(state, Some(MermaidDiagram::Flowchart(f)) if f.is_state_diagram && f.nodes.len() == 4));

        let cls = parse_mermaid("classDiagram\nclass Animal {\n  +String name\n}\nDog --|> Animal : extends");
        assert!(matches!(cls, Some(MermaidDiagram::Class(c)) if c.classes.len() == 2 && c.relations.len() == 1));

        let er = parse_mermaid("erDiagram\nUSER ||--o{ ORDER : places");
        assert!(matches!(er, Some(MermaidDiagram::Er(e)) if e.entities.len() == 2 && e.relations.len() == 1));

        let pie = parse_mermaid("pie title Stack\n\"Rust\" : 60\n\"TS\" : 40");
        assert!(matches!(pie, Some(MermaidDiagram::Pie(p)) if p.title == "Stack" && p.slices.len() == 2));

        let mm = parse_mermaid("mindmap\n  root((CodeAny))\n    Desktop\n    CLI");
        assert!(matches!(mm, Some(MermaidDiagram::Mindmap(m)) if m.root.label == "CodeAny" && m.root.children.len() == 2));

        let tl = parse_mermaid("timeline\n  title Roadmap\n  Q1 : Alpha : Beta\n  Q2 : GA");
        assert!(matches!(tl, Some(MermaidDiagram::Timeline(t)) if t.periods.len() == 2));
    }

    #[test]
    fn incomplete_streaming_mermaid_returns_none() {
        assert!(parse_mermaid("flowchart LR").is_none());
        assert!(parse_mermaid("   ").is_none());
        assert!(parse_mermaid("unknownDiagram\n  foo").is_none());
    }
}
