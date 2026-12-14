//! Conversation Thread Map: extracts the root goal, branching/converging
//! timeline graph, and actionable leftover to-dos from a thread's transcript.
//!
//! Works in two layers:
//! 1. **Instant local analysis** (`analyze`): zero-latency, zero-token, bilingual
//!    (EN + ZH) heuristic graph & to-do extractor that works offline for every
//!    agent.
//! 2. **Optional AI refinement** (`refine_with_ai`): invokes a fast local agent
//!    CLI in the background to produce a higher-accuracy semantic flowchart
//!    (topic grouping, branch/merge labels, subtle leftover to-dos) and caches
//!    the result on disk.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::threads::{ChatItem, Thread};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnalysisSource {
    #[default]
    Heuristic,
    AiEnhanced,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    #[default]
    InProgress,
    Detoured,
    Converged,
    Completed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalSummary {
    pub title: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub status: GoalStatus,
    #[serde(default)]
    pub origin_turn: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Root,
    #[default]
    Milestone,
    BranchStart,
    BranchStep,
    Converge,
    Blocker,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    #[default]
    Done,
    Active,
    Error,
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapNode {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    /// First turn row index (matches `AgentPanel::chat_turns` / `chat_list`).
    pub turn_start: usize,
    /// Last turn row index covered by this node (inclusive).
    pub turn_end: usize,
    /// Visual lane: `0` = main track, `1` = side branch, `2` = secondary branch.
    #[serde(default)]
    pub lane: u8,
    #[serde(default)]
    pub kind: NodeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_label: Option<String>,
    /// When `kind == NodeKind::Converge`, which side lane merged back into `lane`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub converged_from_lane: Option<u8>,
    #[serde(default)]
    pub status: NodeStatus,
    #[serde(default)]
    pub touched_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoSource {
    Plan,
    #[default]
    Explicit,
    UnresolvedError,
    PendingQuestion,
    AiExtracted,
    Manual,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadTodo {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub source: TodoSource,
    #[serde(default)]
    pub turn_ix: usize,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub dismissed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadMap {
    pub thread_id: u64,
    pub item_count: usize,
    pub turn_count: usize,
    #[serde(default)]
    pub source: AnalysisSource,
    pub root_goal: GoalSummary,
    #[serde(default)]
    pub nodes: Vec<MapNode>,
    #[serde(default)]
    pub todos: Vec<ThreadTodo>,
}

impl ThreadMap {
    pub fn branch_count(&self) -> usize {
        self.nodes
            .iter()
            .filter(|n| matches!(n.kind, NodeKind::BranchStart))
            .count()
    }

    pub fn open_todo_count(&self) -> usize {
        self.todos.iter().filter(|t| !t.done && !t.dismissed).count()
    }
}

/// Persisted per-thread overrides (checkboxes, dismissed items, cached AI map).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ThreadMapState {
    #[serde(default)]
    pub todo_done: HashMap<String, bool>,
    #[serde(default)]
    pub todo_dismissed: HashSet<String>,
    #[serde(default)]
    pub ai_cache: Option<ThreadMap>,
}

pub fn state_path(thread_id: u64) -> PathBuf {
    crate::paths::home()
        .join("thread-maps")
        .join(format!("{thread_id}.json"))
}

pub fn load_state(thread_id: u64) -> ThreadMapState {
    let path = state_path(thread_id);
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_state(thread_id: u64, state: &ThreadMapState) {
    let path = state_path(thread_id);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(state) {
        let _ = std::fs::write(&path, bytes);
    }
}

pub fn apply_state(map: &mut ThreadMap, state: &ThreadMapState) {
    for todo in &mut map.todos {
        if let Some(&done) = state.todo_done.get(&todo.id) {
            todo.done = done;
        }
        if state.todo_dismissed.contains(&todo.id) {
            todo.dismissed = true;
        }
    }
}

// ---------------------------------------------------------------------------
// Turn extraction (mirrors AgentPanel::split_turns 1:1)
// ---------------------------------------------------------------------------

struct RawTurn {
    turn_ix: usize,
    user_text: String,
    assistant_text: String,
    all_assistant_text: String,
    touched_files: Vec<String>,
    errors: Vec<String>,
    plan: Option<Vec<(String, String)>>,
    pending_questions: Vec<String>,
    pending_approvals: Vec<String>,
    duration_ms: Option<u64>,
    timestamp: Option<u64>,
    finished: bool,
    has_images: bool,
}

fn split_raw_turns(items: &[ChatItem]) -> Vec<RawTurn> {
    let mut groups: Vec<(Option<usize>, Vec<usize>)> = Vec::new();
    let mut user: Option<usize> = None;
    let mut body: Vec<usize> = Vec::new();

    for (ix, item) in items.iter().enumerate() {
        if matches!(item, ChatItem::User(_)) {
            if user.is_some() || !body.is_empty() {
                groups.push((user, std::mem::take(&mut body)));
            }
            user = Some(ix);
        } else {
            body.push(ix);
        }
    }
    if user.is_some() || !body.is_empty() {
        groups.push((user, body));
    }

    groups
        .into_iter()
        .enumerate()
        .map(|(turn_ix, (u, body))| {
            let (user_text, has_images, user_at) = match u.and_then(|ix| items.get(ix)) {
                Some(ChatItem::User(msg)) => {
                    (strip_injected_tags(&msg.text), !msg.images.is_empty(), msg.at)
                }
                _ => (String::new(), false, None),
            };

            let mut assistant_parts: Vec<String> = Vec::new();
            let mut touched_files: Vec<String> = Vec::new();
            let mut seen_files: HashSet<String> = HashSet::new();
            let mut errors: Vec<String> = Vec::new();
            let mut plan: Option<Vec<(String, String)>> = None;
            let mut pending_questions: Vec<String> = Vec::new();
            let mut pending_approvals: Vec<String> = Vec::new();
            let mut duration_ms = None;
            let mut timestamp = user_at;
            let mut finished = false;

            for &ix in &body {
                match &items[ix] {
                    ChatItem::Assistant(text) => {
                        let cleaned = clean_assistant_text(text);
                        if !cleaned.is_empty() {
                            assistant_parts.push(cleaned);
                        }
                    }
                    ChatItem::Tool { path: Some(p), .. } => {
                        let raw = p.to_string_lossy().trim().to_string();
                        if !raw.is_empty() && seen_files.insert(raw.clone()) {
                            touched_files.push(raw);
                        }
                    }
                    ChatItem::Error(err) => {
                        let trimmed = err.trim();
                        if !trimmed.is_empty() {
                            errors.push(trimmed.to_string());
                        }
                    }
                    ChatItem::Plan(entries) => {
                        plan = Some(
                            entries
                                .iter()
                                .map(|e| (e.content.trim().to_string(), e.status.trim().to_string()))
                                .filter(|(c, _)| !c.is_empty())
                                .collect(),
                        );
                    }
                    ChatItem::Question {
                        questions,
                        answers: None,
                        resolved_by: None,
                        ..
                    } => {
                        for q in questions {
                            let label = q.prompt.trim();
                            if !label.is_empty() {
                                pending_questions.push(label.to_string());
                            }
                        }
                    }
                    ChatItem::Approval {
                        title,
                        decision: None,
                        ..
                    } => {
                        let label = title.trim();
                        if !label.is_empty() {
                            pending_approvals.push(label.to_string());
                        }
                    }
                    ChatItem::TurnEnd { ms, at, .. } => {
                        finished = true;
                        duration_ms = *ms;
                        if at.is_some() {
                            timestamp = *at;
                        }
                    }
                    _ => {}
                }
            }

            let assistant_text = assistant_parts.last().cloned().unwrap_or_default();
            let all_assistant_text = assistant_parts.join("\n");

            RawTurn {
                turn_ix,
                user_text,
                assistant_text,
                all_assistant_text,
                touched_files,
                errors,
                plan,
                pending_questions,
                pending_approvals,
                duration_ms,
                timestamp,
                finished,
                has_images,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Instant local analyzer (Engine A)
// ---------------------------------------------------------------------------

/// Build a `ThreadMap` synchronously from `thread` with zero external calls.
pub fn analyze(thread: &Thread, running: bool) -> ThreadMap {
    let raw_turns = split_raw_turns(&thread.items);
    let turn_count = raw_turns.len();
    let item_count = thread.items.len();

    if raw_turns.is_empty() {
        return ThreadMap {
            thread_id: thread.id,
            item_count,
            turn_count: 0,
            source: AnalysisSource::Heuristic,
            root_goal: GoalSummary {
                title: fallback_thread_title(thread),
                detail: String::new(),
                status: GoalStatus::InProgress,
                origin_turn: 0,
            },
            nodes: Vec::new(),
            todos: Vec::new(),
        };
    }

    // Locate the first real user turn as origin.
    let origin_idx = raw_turns
        .iter()
        .position(|t| !t.user_text.trim().is_empty() || t.has_images)
        .unwrap_or(0);

    let origin_turn = &raw_turns[origin_idx];
    let root_title = distill_title(&origin_turn.user_text, origin_turn.has_images)
        .unwrap_or_else(|| fallback_thread_title(thread));
    let root_detail = first_meaningful_snippet(&origin_turn.user_text, 160);

    let mut main_tokens = tokenize(&origin_turn.user_text);
    main_tokens.extend(tokenize(&origin_turn.assistant_text).into_iter().take(24));
    let mut main_files: HashSet<String> = origin_turn
        .touched_files
        .iter()
        .map(|f| file_stem_key(f))
        .collect();

    let mut branch_tokens: HashSet<String> = HashSet::new();
    let mut branch_files: HashSet<String> = HashSet::new();
    let mut current_lane: u8 = 0;
    let mut active_branch_label: Option<String> = None;

    let mut nodes: Vec<MapNode> = Vec::new();
    let last_idx = raw_turns.len().saturating_sub(1);

    for (idx, turn) in raw_turns.iter().enumerate() {
        let is_live = running && idx == last_idx && !turn.finished;
        let has_error = !turn.errors.is_empty();
        let status = if is_live {
            NodeStatus::Active
        } else if has_error {
            NodeStatus::Error
        } else if !turn.pending_questions.is_empty() || !turn.pending_approvals.is_empty() {
            NodeStatus::Pending
        } else {
            NodeStatus::Done
        };

        let title = distill_title(&turn.user_text, turn.has_images)
            .or_else(|| {
                if !turn.errors.is_empty() {
                    Some(truncate_chars(&turn.errors[0], 48))
                } else {
                    distill_title(&turn.assistant_text, false)
                }
            })
            .unwrap_or_else(|| format!("Turn #{}", turn.turn_ix + 1));

        let summary = if !turn.errors.is_empty() {
            truncate_chars(&turn.errors[0], 110)
        } else if !turn.assistant_text.is_empty() {
            first_meaningful_snippet(&turn.assistant_text, 110)
        } else if is_live {
            "Working…".to_string()
        } else {
            String::new()
        };

        let turn_tokens = tokenize(&turn.user_text);
        let turn_file_keys: HashSet<String> = turn
            .touched_files
            .iter()
            .map(|f| file_stem_key(f))
            .collect();

        let lane;
        let kind;
        let mut branch_label: Option<String> = None;
        let mut converged_from_lane: Option<u8> = None;

        if idx == origin_idx {
            lane = 0;
            kind = NodeKind::Root;
            current_lane = 0;
        } else if idx < origin_idx {
            lane = 0;
            kind = NodeKind::Milestone;
        } else {
            let explicit_detour = has_detour_cue(&turn.user_text);
            let explicit_return = has_return_cue(&turn.user_text);
            let short_followup = is_short_followup(&turn.user_text);

            let main_sim = combined_similarity(
                &turn_tokens,
                &turn_file_keys,
                &main_tokens,
                &main_files,
            );
            let branch_sim = if current_lane > 0 {
                combined_similarity(
                    &turn_tokens,
                    &turn_file_keys,
                    &branch_tokens,
                    &branch_files,
                )
            } else {
                0.0
            };

            if current_lane == 0 {
                let semantic_drift = !short_followup
                    && !explicit_return
                    && turn_tokens.len() >= 4
                    && main_tokens.len() >= 4
                    && main_sim < 0.06
                    && (turn_file_keys.is_empty()
                        || main_files.is_empty()
                        || turn_file_keys.is_disjoint(&main_files));

                if explicit_detour || semantic_drift {
                    current_lane = 1;
                    lane = 1;
                    kind = NodeKind::BranchStart;
                    let label = truncate_chars(&title, 26);
                    active_branch_label = Some(label.clone());
                    branch_label = Some(label);
                    branch_tokens = turn_tokens.clone();
                    branch_tokens.extend(tokenize(&turn.assistant_text).into_iter().take(16));
                    branch_files = turn_file_keys.clone();
                } else {
                    lane = 0;
                    kind = if has_error {
                        NodeKind::Blocker
                    } else {
                        NodeKind::Milestone
                    };
                    // Keep main vocabulary anchored to root while absorbing direct extensions.
                    if main_tokens.len() < 120 {
                        main_tokens.extend(turn_tokens.iter().take(12).cloned());
                    }
                    main_files.extend(turn_file_keys.iter().cloned());
                }
            } else {
                // Currently on a side branch (`current_lane == 1`).
                let semantic_return = !short_followup
                    && !explicit_detour
                    && main_sim >= 0.14
                    && main_sim > branch_sim * 1.15;

                if explicit_return || semantic_return {
                    converged_from_lane = Some(current_lane);
                    current_lane = 0;
                    lane = 0;
                    kind = NodeKind::Converge;
                    branch_label = active_branch_label.take();
                    branch_tokens.clear();
                    branch_files.clear();
                    if main_tokens.len() < 120 {
                        main_tokens.extend(turn_tokens.iter().take(10).cloned());
                    }
                    main_files.extend(turn_file_keys.iter().cloned());
                } else if explicit_detour && !short_followup && branch_sim < 0.06 {
                    // Pivoted from one side topic to another side topic.
                    lane = 1;
                    kind = NodeKind::BranchStart;
                    let label = truncate_chars(&title, 26);
                    active_branch_label = Some(label.clone());
                    branch_label = Some(label);
                    branch_tokens = turn_tokens.clone();
                    branch_files = turn_file_keys.clone();
                } else {
                    lane = current_lane;
                    kind = if has_error {
                        NodeKind::Blocker
                    } else {
                        NodeKind::BranchStep
                    };
                    if branch_tokens.len() < 90 {
                        branch_tokens.extend(turn_tokens.iter().take(12).cloned());
                    }
                    branch_files.extend(turn_file_keys.iter().cloned());
                }
            }
        }

        // Collapse tiny acknowledgement-only turns into the previous node on the same lane
        // so the graph stays readable in long conversations.
        let can_fold_into_prev = idx > origin_idx
            && is_micro_ack(&turn.user_text)
            && !has_error
            && turn.touched_files.is_empty()
            && nodes
                .last()
                .is_some_and(|prev| prev.lane == lane && prev.kind != NodeKind::Root);

        if can_fold_into_prev {
            if let Some(prev) = nodes.last_mut() {
                prev.turn_end = turn.turn_ix;
                prev.status = status;
                if !summary.is_empty() {
                    prev.summary = summary;
                }
                if let (Some(a), Some(b)) = (prev.duration_ms, turn.duration_ms) {
                    prev.duration_ms = Some(a + b);
                } else if turn.duration_ms.is_some() {
                    prev.duration_ms = turn.duration_ms;
                }
                if turn.timestamp.is_some() {
                    prev.timestamp = turn.timestamp;
                }
                continue;
            }
        }

        let files: Vec<String> = turn.touched_files.iter().take(3).cloned().collect();
        nodes.push(MapNode {
            id: format!("n-{}", turn.turn_ix),
            title,
            summary,
            turn_start: turn.turn_ix,
            turn_end: turn.turn_ix,
            lane,
            kind,
            branch_label,
            converged_from_lane,
            status,
            touched_files: files,
            duration_ms: turn.duration_ms,
            timestamp: turn.timestamp,
        });
    }

    let todos = extract_todos(&raw_turns);

    // Determine overall goal status.
    let has_converge = nodes.iter().any(|n| n.kind == NodeKind::Converge);
    let open_todos = todos.iter().filter(|t| !t.done && !t.dismissed).count();
    let goal_status = if current_lane > 0 {
        GoalStatus::Detoured
    } else if has_converge {
        GoalStatus::Converged
    } else if !running
        && open_todos == 0
        && raw_turns
            .iter()
            .rev()
            .find_map(|t| t.plan.as_ref())
            .is_some_and(|entries| !entries.is_empty() && entries.iter().all(|(_, s)| is_plan_done(s)))
    {
        GoalStatus::Completed
    } else {
        GoalStatus::InProgress
    };

    ThreadMap {
        thread_id: thread.id,
        item_count,
        turn_count,
        source: AnalysisSource::Heuristic,
        root_goal: GoalSummary {
            title: root_title,
            detail: root_detail,
            status: goal_status,
            origin_turn: origin_idx,
        },
        nodes,
        todos,
    }
}

// ---------------------------------------------------------------------------
// To-do extraction
// ---------------------------------------------------------------------------

fn extract_todos(turns: &[RawTurn]) -> Vec<ThreadTodo> {
    let mut todos: Vec<ThreadTodo> = Vec::new();
    let mut seen_norm: HashSet<String> = HashSet::new();

    let mut push_todo = |text: String, source: TodoSource, turn_ix: usize, done: bool| {
        let cleaned = clean_todo_text(&text);
        if cleaned.chars().count() < 4 {
            return;
        }
        let norm = normalize_for_dedupe(&cleaned);
        if norm.is_empty() || !seen_norm.insert(norm.clone()) {
            return;
        }
        let id = stable_todo_id(&norm);
        todos.push(ThreadTodo {
            id,
            text: truncate_chars(&cleaned, 140),
            source,
            turn_ix,
            done,
            dismissed: false,
        });
    };

    // 1. Latest structured Plan entries (highest signal).
    if let Some((turn_ix, entries)) = turns
        .iter()
        .rev()
        .find_map(|t| t.plan.as_ref().map(|p| (t.turn_ix, p)))
    {
        for (content, status) in entries {
            push_todo(content.clone(), TodoSource::Plan, turn_ix, is_plan_done(status));
        }
    }

    // 2. Pending questions & approvals.
    for turn in turns {
        for q in &turn.pending_questions {
            push_todo(format!("Answer: {q}"), TodoSource::PendingQuestion, turn.turn_ix, false);
        }
        for a in &turn.pending_approvals {
            push_todo(format!("Approve: {a}"), TodoSource::PendingQuestion, turn.turn_ix, false);
        }
    }

    // 3. Unresolved error on the latest turn.
    if let Some(last) = turns.last() {
        if let Some(err) = last.errors.last() {
            push_todo(
                format!("Resolve error: {}", truncate_chars(err, 100)),
                TodoSource::UnresolvedError,
                last.turn_ix,
                false,
            );
        }
    }

    // 4. Explicit deferred / follow-up items & unchecked markdown checkboxes.
    for turn in turns {
        for (text, done) in scan_text_todos(&turn.user_text) {
            push_todo(text, TodoSource::Explicit, turn.turn_ix, done);
        }
        for (text, done) in scan_text_todos(&turn.all_assistant_text) {
            push_todo(text, TodoSource::Explicit, turn.turn_ix, done);
        }
    }

    // Put open items first, then completed items.
    todos.sort_by_key(|t| (t.done, t.turn_ix));
    todos
}

fn scan_text_todos(text: &str) -> Vec<(String, bool)> {
    let mut results = Vec::new();
    let mut in_code_fence = false;

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            in_code_fence = !in_code_fence;
            continue;
        }
        if in_code_fence || trimmed.is_empty() {
            continue;
        }

        // Markdown unchecked/checked task list items: `- [ ] ...` / `* [ ] ...`
        if let Some(rest) = strip_checkbox_prefix(trimmed) {
            let (done, body) = rest;
            if !body.is_empty() && body.chars().count() <= 180 {
                results.push((body.to_string(), done));
            }
            continue;
        }

        // Explicit TODO / FIXME prefixes.
        let lower = trimmed.to_lowercase();
        for prefix in ["todo:", "todo：", "fixme:", "fixme：", "待办:", "待办：", "遗留:", "遗留："] {
            if let Some(pos) = lower.find(prefix) {
                let after = trimmed[pos + prefix.len()..].trim();
                if after.chars().count() >= 4 && after.chars().count() <= 180 {
                    results.push((after.to_string(), false));
                }
                break;
            }
        }

        // Conversational deferred work cues (keep conservative to avoid noise).
        if trimmed.chars().count() >= 8 && trimmed.chars().count() <= 140 && has_deferred_todo_cue(&lower) {
            // Skip questions asking whether to do something unless clearly a follow-up item.
            if !trimmed.ends_with('?') && !trimmed.ends_with('？') {
                results.push((trimmed.to_string(), false));
            }
        }
    }

    results
}

fn strip_checkbox_prefix(line: &str) -> Option<(bool, &str)> {
    let rest = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .or_else(|| line.strip_prefix("• "))?;
    if let Some(body) = rest.strip_prefix("[ ] ") {
        Some((false, body.trim()))
    } else if let Some(body) = rest.strip_prefix("[x] ").or_else(|| rest.strip_prefix("[X] ")) {
        Some((true, body.trim()))
    } else {
        None
    }
}

fn has_deferred_todo_cue(lower: &str) -> bool {
    const CUES: &[&str] = &[
        "回头补",
        "回头再",
        "之后再",
        "后面再",
        "先跳过",
        "暂不处理",
        "暂时跳过",
        "别忘了",
        "还没处理",
        "有待完善",
        "后续需要",
        "遗留问题",
        "遗留事项",
        "follow-up:",
        "follow up:",
        "leftover:",
        "remaining:",
        "still need to ",
        "we still need to ",
        "skip for now",
        "don't forget to ",
        "remember to ",
        "later we should ",
    ];
    CUES.iter().any(|cue| lower.contains(cue))
}

fn is_plan_done(status: &str) -> bool {
    matches!(
        status.trim().to_lowercase().as_str(),
        "completed" | "done" | "finished" | "cancelled" | "skipped"
    )
}

fn clean_todo_text(text: &str) -> String {
    let trimmed = text
        .trim()
        .trim_start_matches(|c: char| matches!(c, '-' | '*' | '•' | '·' | '>'))
        .trim();
    // Strip simple markdown bold wrappers.
    trimmed.replace("**", "")
}

fn normalize_for_dedupe(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric() || is_cjk(*c))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn stable_todo_id(norm: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    norm.hash(&mut h);
    format!("td-{:016x}", h.finish())
}

// ---------------------------------------------------------------------------
// Optional AI refinement (Engine B)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct AiMapPayload {
    root_goal: AiGoalPayload,
    #[serde(default)]
    nodes: Vec<AiNodePayload>,
    #[serde(default)]
    todos: Vec<AiTodoPayload>,
}

#[derive(Deserialize)]
struct AiGoalPayload {
    title: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Deserialize)]
struct AiNodePayload {
    title: String,
    #[serde(default)]
    summary: String,
    turn_start: usize,
    #[serde(default)]
    turn_end: Option<usize>,
    #[serde(default)]
    lane: u8,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    branch_label: Option<String>,
    #[serde(default)]
    converged_from_lane: Option<u8>,
}

#[derive(Deserialize)]
struct AiTodoPayload {
    text: String,
    #[serde(default)]
    turn_ix: usize,
    #[serde(default)]
    done: bool,
}

/// Runs a fast, tool-free local agent CLI to semantically organize a thread
/// into a branching/converging map + leftover to-dos. Blocks; run on a
/// background thread.
pub fn refine_with_ai(thread: &Thread, running: bool) -> Result<ThreadMap, String> {
    let base = analyze(thread, running);
    let raw_turns = split_raw_turns(&thread.items);
    if raw_turns.is_empty() {
        return Ok(base);
    }

    let prompt = build_ai_prompt(thread, &raw_turns);
    let raw_output = invoke_local_summarizer(&thread.agent, &prompt)?;
    let json_str = extract_json_object(&raw_output)
        .ok_or_else(|| "AI response did not contain a valid JSON map".to_string())?;
    let payload: AiMapPayload = serde_json::from_str(json_str)
        .map_err(|err| format!("Could not parse AI map JSON: {err}"))?;

    let max_turn = raw_turns.len().saturating_sub(1);
    let goal_status = match payload.root_goal.status.as_deref() {
        Some("detoured") => GoalStatus::Detoured,
        Some("converged") => GoalStatus::Converged,
        Some("completed") => GoalStatus::Completed,
        _ => base.root_goal.status,
    };

    let mut nodes: Vec<MapNode> = payload
        .nodes
        .into_iter()
        .enumerate()
        .map(|(i, n)| {
            let ts = n.turn_start.min(max_turn);
            let te = n.turn_end.unwrap_or(ts).clamp(ts, max_turn);
            let lane = n.lane.min(2);
            let kind = match n.kind.as_deref() {
                Some("root") => NodeKind::Root,
                Some("branch_start") => NodeKind::BranchStart,
                Some("branch_step") => NodeKind::BranchStep,
                Some("converge") => NodeKind::Converge,
                Some("blocker") => NodeKind::Blocker,
                _ if i == 0 => NodeKind::Root,
                _ if lane > 0 => NodeKind::BranchStep,
                _ => NodeKind::Milestone,
            };

            // Collect files, status, duration, timestamp from covered turns.
            let mut files = Vec::new();
            let mut seen = HashSet::new();
            let mut duration_ms = 0u64;
            let mut has_duration = false;
            let mut timestamp = None;
            let mut has_error = false;
            let mut is_live = false;
            let mut pending = false;
            for t in &raw_turns[ts..=te] {
                for f in &t.touched_files {
                    if files.len() < 3 && seen.insert(f.clone()) {
                        files.push(f.clone());
                    }
                }
                if let Some(ms) = t.duration_ms {
                    duration_ms += ms;
                    has_duration = true;
                }
                if t.timestamp.is_some() {
                    timestamp = t.timestamp;
                }
                if !t.errors.is_empty() {
                    has_error = true;
                }
                if !t.pending_questions.is_empty() || !t.pending_approvals.is_empty() {
                    pending = true;
                }
                if running && t.turn_ix == max_turn && !t.finished {
                    is_live = true;
                }
            }

            let status = if is_live {
                NodeStatus::Active
            } else if has_error {
                NodeStatus::Error
            } else if pending {
                NodeStatus::Pending
            } else {
                NodeStatus::Done
            };

            MapNode {
                id: format!("ai-{i}-{ts}"),
                title: truncate_chars(n.title.trim(), 60),
                summary: truncate_chars(n.summary.trim(), 120),
                turn_start: ts,
                turn_end: te,
                lane,
                kind,
                branch_label: n.branch_label.map(|s| truncate_chars(s.trim(), 28)),
                converged_from_lane: n
                    .converged_from_lane
                    .or_else(|| (kind == NodeKind::Converge).then_some(1)),
                status,
                touched_files: files,
                duration_ms: has_duration.then_some(duration_ms),
                timestamp,
            }
        })
        .collect();

    if nodes.is_empty() {
        nodes = base.nodes;
    }

    // Merge AI todos with structured Plan / Pending todos from base.
    let mut todos = Vec::new();
    let mut seen_norm = HashSet::new();

    for t in payload.todos {
        let cleaned = clean_todo_text(&t.text);
        let norm = normalize_for_dedupe(&cleaned);
        if cleaned.chars().count() >= 4 && seen_norm.insert(norm.clone()) {
            todos.push(ThreadTodo {
                id: stable_todo_id(&norm),
                text: truncate_chars(&cleaned, 140),
                source: TodoSource::AiExtracted,
                turn_ix: t.turn_ix.min(max_turn),
                done: t.done,
                dismissed: false,
            });
        }
    }
    for t in base.todos {
        if matches!(
            t.source,
            TodoSource::Plan | TodoSource::PendingQuestion | TodoSource::UnresolvedError
        ) {
            let norm = normalize_for_dedupe(&t.text);
            if seen_norm.insert(norm) {
                todos.push(t);
            }
        }
    }
    todos.sort_by_key(|t| (t.done, t.turn_ix));

    Ok(ThreadMap {
        thread_id: thread.id,
        item_count: thread.items.len(),
        turn_count: raw_turns.len(),
        source: AnalysisSource::AiEnhanced,
        root_goal: GoalSummary {
            title: truncate_chars(payload.root_goal.title.trim(), 80),
            detail: truncate_chars(payload.root_goal.detail.trim(), 180),
            status: goal_status,
            origin_turn: base.root_goal.origin_turn,
        },
        nodes,
        todos,
    })
}

fn build_ai_prompt(thread: &Thread, turns: &[RawTurn]) -> String {
    let mut digest = String::new();
    // Keep digest compact (~12k chars max) so the summarizer responds fast.
    for t in turns.iter().take(60) {
        let u = truncate_chars(t.user_text.trim(), 320).replace('\n', " ");
        let a = truncate_chars(t.assistant_text.trim(), 280).replace('\n', " ");
        digest.push_str(&format!("[Turn {}]\nUser: {}\n", t.turn_ix, u));
        if !a.is_empty() {
            digest.push_str(&format!("Assistant: {}\n", a));
        }
        if !t.touched_files.is_empty() {
            let labels: Vec<String> = t.touched_files.iter().map(|f| short_file_label(f)).collect();
            digest.push_str(&format!("Files: {}\n", labels.join(", ")));
        }
        if !t.errors.is_empty() {
            digest.push_str(&format!("Error: {}\n", truncate_chars(&t.errors[0], 140)));
        }
        if digest.len() > 12_000 {
            break;
        }
    }

    format!(
        "Analyze this AI coding conversation and return ONLY a single raw JSON object (no markdown fences, no commentary). \
Use the SAME language as the user's messages (e.g. Chinese if the user writes in Chinese, English otherwise).\n\n\
Requirements:\n\
1. `root_goal`: The original problem the user opened this conversation to solve (`title`, `detail`, `status`: one of `in_progress`, `detoured`, `converged`, `completed`).\n\
2. `nodes`: Group consecutive micro-turns into concise milestone nodes forming a flowchart timeline:\n\
   - `lane`: 0 for the main track solving `root_goal`; 1 for a side detour / tangent / separate bug investigation.\n\
   - `kind`: `root` (first main node), `milestone` (main progress), `branch_start` (when conversation diverges into a side topic), `branch_step` (continuing on branch), `converge` (returning from branch back to lane 0, with `converged_from_lane: 1`), or `blocker` (error/stuck).\n\
   - `turn_start` and `turn_end`: 0-based turn indices from the transcript below.\n\
   - `branch_label`: short label for a side branch when `kind` is `branch_start` or `converge`.\n\
3. `todos`: Unfinished / deferred / follow-up items mentioned in the conversation (`text`, `turn_ix`, `done`). Omit already-completed trivial chatter.\n\n\
JSON Schema:\n\
{{\"root_goal\":{{\"title\":\"...\",\"detail\":\"...\",\"status\":\"in_progress\"}},\"nodes\":[{{\"title\":\"...\",\"summary\":\"...\",\"turn_start\":0,\"turn_end\":0,\"lane\":0,\"kind\":\"root\",\"branch_label\":null,\"converged_from_lane\":null}}],\"todos\":[{{\"text\":\"...\",\"turn_ix\":0,\"done\":false}}]}}\n\n\
Thread title: {}\nTranscript:\n{}",
        thread.title, digest
    )
}

fn invoke_local_summarizer(preferred_agent: &str, prompt: &str) -> Result<String, String> {
    let path_var = agl::shellenv::path_var();
    let base = crate::agl_bridge::agent_base(preferred_agent);

    let mut candidates: Vec<&str> = Vec::new();
    match base.as_str() {
        "claude" => candidates.extend(["claude", "gemini", "codex"]),
        "gemini" => candidates.extend(["gemini", "claude", "codex"]),
        "codex" => candidates.extend(["codex", "claude", "gemini"]),
        _ => candidates.extend(["claude", "gemini", "codex"]),
    }

    let mut last_err = "No supported local CLI (claude / gemini / codex) found for AI analysis.".to_string();

    for cli in candidates {
        let Some(bin) = agl::shellenv::which(cli) else {
            continue;
        };
        let mut cmd = crate::command(&bin);
        cmd.env("PATH", &path_var);
        match cli {
            "claude" => {
                cmd.args(["-p", prompt, "--output-format", "text", "--tools", ""]);
            }
            "gemini" => {
                cmd.args(["-p", prompt]);
            }
            "codex" => {
                cmd.args(["exec", "--skip-git-repo-check", prompt]);
            }
            _ => continue,
        }
        match cmd.output() {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !text.is_empty() {
                    return Ok(text);
                }
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                if !stderr.is_empty() {
                    last_err = format!("{cli}: {stderr}");
                }
            }
            Err(err) => {
                last_err = format!("{cli}: {err}");
            }
        }
    }

    Err(last_err)
}

fn extract_json_object(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return Some(trimmed);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    (end > start).then(|| &trimmed[start..=end])
}

// ---------------------------------------------------------------------------
// Text, token, and similarity utilities
// ---------------------------------------------------------------------------

fn fallback_thread_title(thread: &Thread) -> String {
    let title = crate::threads::display_title(&thread.title);
    if title.trim().is_empty() {
        "Conversation".to_string()
    } else {
        title
    }
}

/// Remove injected `<codeany-*>...</codeany-*>` XML briefing blocks from user text.
fn strip_injected_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<codeany-") {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        if let Some(gt) = after.find('>') {
            let tag_name = &after[1..gt];
            let close_tag = format!("</{tag_name}>");
            if let Some(end) = after.find(&close_tag) {
                rest = &after[end + close_tag.len()..];
                continue;
            }
        }
        // Unclosed tag; keep remainder to avoid eating user text.
        out.push_str(after);
        rest = "";
        break;
    }
    out.push_str(rest);
    out.trim().to_string()
}

fn clean_assistant_text(text: &str) -> String {
    let mut lines = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if !trimmed.is_empty() {
            lines.push(trimmed);
        }
    }
    lines.join("\n")
}

fn distill_title(text: &str, has_images: bool) -> Option<String> {
    let cleaned = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("```"))?;
    let stripped = cleaned
        .trim_start_matches(|c: char| matches!(c, '#' | '>' | '-' | '*' | '•'))
        .trim()
        .replace("**", "");
    if stripped.is_empty() {
        return has_images.then(|| "Image attachment".to_string());
    }
    // Cut at the first sentence terminator if the line is long.
    let sentence = split_first_sentence(&stripped);
    Some(truncate_chars(sentence, 56))
}

fn first_meaningful_snippet(text: &str, max_chars: usize) -> String {
    let mut combined = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("```") || t == "---" {
            continue;
        }
        let cleaned = t
            .trim_start_matches(|c: char| matches!(c, '#' | '>' | '-' | '*' | '•'))
            .trim()
            .replace("**", "");
        if cleaned.is_empty() {
            continue;
        }
        if !combined.is_empty() {
            combined.push(' ');
        }
        combined.push_str(&cleaned);
        if combined.chars().count() >= max_chars {
            break;
        }
    }
    truncate_chars(&combined, max_chars)
}

fn split_first_sentence(s: &str) -> &str {
    for (idx, ch) in s.char_indices() {
        if matches!(ch, '。' | '！' | '？' | '\n') && idx >= 12 {
            return &s[..idx];
        }
        if matches!(ch, '.' | '!' | '?') && idx >= 20 {
            let next = s[idx + ch.len_utf8()..].chars().next();
            if next.is_none_or(char::is_whitespace) {
                return &s[..idx];
            }
        }
    }
    s
}

fn truncate_chars(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", flat[..cut].trim_end()),
        None => flat,
    }
}

pub fn short_file_label(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = trimmed
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    match parts.len() {
        0 => String::new(),
        1 => parts[0].to_string(),
        n => format!("{}/{}", parts[n - 2], parts[n - 1]),
    }
}

fn file_stem_key(short_path: &str) -> String {
    short_path
        .rsplit('/')
        .next()
        .unwrap_or(short_path)
        .split('.')
        .next()
        .unwrap_or(short_path)
        .to_lowercase()
}

fn has_detour_cue(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    const CUES: &[&str] = &[
        "顺便",
        "另外问",
        "另外看",
        "另外一个",
        "插一句",
        "插个问题",
        "题外话",
        "先看下",
        "先查下",
        "先排查",
        "先不管",
        "岔开",
        "旁路",
        "先问一个",
        "by the way",
        "btw",
        "side note",
        "unrelated",
        "off topic",
        "off-topic",
        "quick question",
        "tangent",
        "separately,",
        "before that,",
        "hold on,",
        "wait,",
        "meanwhile,",
    ];
    CUES.iter().any(|c| lower.contains(c))
}

fn has_return_cue(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    const CUES: &[&str] = &[
        "回到",
        "说回",
        "继续刚才",
        "接着刚才",
        "回到主线",
        "回归",
        "继续原来",
        "言归正传",
        "现在继续",
        "好了继续",
        "back to ",
        "returning to ",
        "anyway,",
        "anyway ",
        "now back ",
        "back on track",
        "continuing the ",
        "resume the ",
        "get back to ",
    ];
    CUES.iter().any(|c| lower.contains(c))
}

fn is_short_followup(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.chars().count() <= 14 || is_micro_ack(trimmed)
}

fn is_micro_ack(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    let cleaned = lower.trim_matches(|c: char| matches!(c, '.' | '!' | '。' | '！' | '~' | ' '));
    matches!(
        cleaned,
        "" | "ok"
            | "okay"
            | "yes"
            | "yeah"
            | "yep"
            | "sure"
            | "go"
            | "go ahead"
            | "continue"
            | "proceed"
            | "lgtm"
            | "sounds good"
            | "do it"
            | "好"
            | "好的"
            | "行"
            | "可以"
            | "继续"
            | "嗯"
            | "收到"
            | "确认"
            | "没问题"
            | "赞"
    )
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF
    )
}

fn tokenize(text: &str) -> HashSet<String> {
    let mut tokens = HashSet::new();

    // 1. ASCII / Latin words & identifiers.
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            if cur.len() >= 3 && !is_en_stopword(&cur) {
                tokens.insert(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() >= 3 && !is_en_stopword(&cur) {
        tokens.insert(cur);
    }

    // 2. CJK bigrams for Chinese semantic matching.
    let mut cjk_run: Vec<char> = Vec::new();
    let flush_cjk = |run: &mut Vec<char>, out: &mut HashSet<String>| {
        if run.len() >= 2 {
            for win in run.windows(2) {
                let gram: String = win.iter().collect();
                if !is_zh_stopword(&gram) {
                    out.insert(gram);
                }
            }
        }
        run.clear();
    };
    for ch in text.chars() {
        if is_cjk(ch) {
            cjk_run.push(ch);
        } else if !cjk_run.is_empty() {
            flush_cjk(&mut cjk_run, &mut tokens);
        }
    }
    if !cjk_run.is_empty() {
        flush_cjk(&mut cjk_run, &mut tokens);
    }

    tokens
}

fn combined_similarity(
    a_tokens: &HashSet<String>,
    a_files: &HashSet<String>,
    b_tokens: &HashSet<String>,
    b_files: &HashSet<String>,
) -> f32 {
    let file_overlap = if !a_files.is_empty() && !b_files.is_empty() {
        let inter = a_files.intersection(b_files).count() as f32;
        let denom = a_files.len().min(b_files.len()).max(1) as f32;
        inter / denom
    } else {
        0.0
    };

    let token_overlap = if !a_tokens.is_empty() && !b_tokens.is_empty() {
        let inter = a_tokens.intersection(b_tokens).count() as f32;
        let denom = a_tokens.len().min(b_tokens.len()).max(1) as f32;
        inter / denom
    } else {
        0.0
    };

    file_overlap.max(token_overlap)
}

fn is_en_stopword(w: &str) -> bool {
    matches!(
        w,
        "the"
            | "and"
            | "for"
            | "with"
            | "this"
            | "that"
            | "from"
            | "have"
            | "has"
            | "are"
            | "was"
            | "were"
            | "can"
            | "could"
            | "should"
            | "would"
            | "will"
            | "please"
            | "help"
            | "need"
            | "want"
            | "just"
            | "also"
            | "then"
            | "than"
            | "when"
            | "what"
            | "where"
            | "which"
            | "why"
            | "how"
            | "you"
            | "your"
            | "our"
            | "not"
            | "but"
            | "all"
            | "any"
            | "some"
            | "make"
            | "let"
            | "check"
            | "look"
            | "see"
            | "use"
            | "using"
            | "into"
            | "about"
            | "here"
            | "there"
    )
}

fn is_zh_stopword(gram: &str) -> bool {
    matches!(
        gram,
        "一下"
            | "可以"
            | "这个"
            | "那个"
            | "帮我"
            | "请问"
            | "现在"
            | "已经"
            | "应该"
            | "需要"
            | "如果"
            | "然后"
            | "但是"
            | "因为"
            | "所以"
            | "就是"
            | "还是"
            | "没有"
            | "不是"
            | "什么"
            | "怎么"
            | "一个"
            | "我们"
            | "这里"
            | "那里"
            | "看看"
            | "知道"
            | "或者"
            | "以及"
            | "还有"
            | "比较"
            | "非常"
            | "可能"
            | "觉得"
            | "想要"
            | "目前"
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::threads::{PlanEntry, Thread, ToolStatus, UserMessage};

    fn user(text: &str) -> ChatItem {
        ChatItem::User(UserMessage {
            text: text.to_string(),
            ..Default::default()
        })
    }

    fn assistant(text: &str) -> ChatItem {
        ChatItem::Assistant(text.to_string())
    }

    fn tool(path: &str) -> ChatItem {
        ChatItem::Tool {
            id: "t".into(),
            title: "Edit".into(),
            detail: None,
            path: Some(PathBuf::from(path)),
            output: None,
            status: ToolStatus::Done,
            code: None,
            images: Vec::new(),
        }
    }

    fn turn_end() -> ChatItem {
        ChatItem::TurnEnd {
            ms: Some(1200),
            at: Some(1_700_000_000),
            usage: None,
        }
    }

    #[test]
    fn detects_branch_and_convergence_with_todos() {
        let mut thread = Thread::new(None, "claude".into(), "edit".into());
        thread.items = vec![
            // Turn 0: Root goal
            user("<codeany-ui>hint</codeany-ui>\n我们需要修复 OAuth 登录过期后自动重连失败的 bug"),
            tool("src/auth/oauth.rs"),
            assistant("我检查了 oauth.rs 的刷新逻辑，发现 refresh_token 过期时没有重建会话。"),
            ChatItem::Plan(vec![
                PlanEntry {
                    content: "修复 OAuth refresh token 重连逻辑".into(),
                    status: "completed".into(),
                },
                PlanEntry {
                    content: "补充 OAuth 过期重连集成测试".into(),
                    status: "pending".into(),
                },
            ]),
            turn_end(),
            // Turn 1: Side branch (detour)
            user("顺便问一下，SQLite 数据库偶尔报 database is locked 怎么排查？"),
            tool("src/storage/db.rs"),
            assistant("SQLite 锁冲突通常是因为没有开启 WAL 模式或 busy_timeout 太短。\n- [ ] 检查 db.rs 的 busy_timeout 配置"),
            turn_end(),
            // Turn 2: Continue side branch
            user("帮我把 db.rs 的 WAL 模式也确认一下"),
            tool("src/storage/db.rs"),
            assistant("已经确认 db.rs 开启了 WAL，但回头补一个并发写入压测。"),
            turn_end(),
            // Turn 3: Converge back to main goal
            user("好了，回到刚才的 OAuth 重连修复，把 oauth.rs 改完吧"),
            tool("src/auth/oauth.rs"),
            assistant("已完成 oauth.rs 的重连逻辑修复，先跳过 Windows 端的 keychain 兼容测试。"),
            turn_end(),
        ];

        let map = analyze(&thread, false);

        assert_eq!(map.turn_count, 4);
        assert!(map.root_goal.title.contains("OAuth"));
        assert_eq!(map.root_goal.status, GoalStatus::Converged);

        assert_eq!(map.nodes.len(), 4);
        assert_eq!(map.nodes[0].kind, NodeKind::Root);
        assert_eq!(map.nodes[0].lane, 0);

        assert_eq!(map.nodes[1].kind, NodeKind::BranchStart);
        assert_eq!(map.nodes[1].lane, 1);

        assert_eq!(map.nodes[2].kind, NodeKind::BranchStep);
        assert_eq!(map.nodes[2].lane, 1);

        assert_eq!(map.nodes[3].kind, NodeKind::Converge);
        assert_eq!(map.nodes[3].lane, 0);
        assert_eq!(map.nodes[3].converged_from_lane, Some(1));

        // Todos should capture pending Plan entry, markdown checkbox, and deferred items.
        assert!(map.open_todo_count() >= 2);
        assert!(map
            .todos
            .iter()
            .any(|t| t.source == TodoSource::Plan && t.text.contains("集成测试") && !t.done));
        assert!(map
            .todos
            .iter()
            .any(|t| t.text.contains("busy_timeout") && !t.done));
    }

    #[test]
    fn folds_micro_ack_turns() {
        let mut thread = Thread::new(None, "codex".into(), "edit".into());
        thread.items = vec![
            user("Implement dark mode theme tokens"),
            assistant("Drafted the theme palette."),
            turn_end(),
            user("Update the sidebar contrast in style.rs"),
            tool("src/style.rs"),
            assistant("Updated sidebar contrast."),
            turn_end(),
            user("好的"),
            assistant("Done!"),
            turn_end(),
        ];

        let map = analyze(&thread, false);
        assert_eq!(map.nodes.len(), 2);
        assert_eq!(map.nodes[1].turn_start, 1);
        assert_eq!(map.nodes[1].turn_end, 2);
    }
}
