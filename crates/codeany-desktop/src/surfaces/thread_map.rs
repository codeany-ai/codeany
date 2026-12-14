//! Thread map surface: shows the conversation's original goal, a branching /
//! converging metro-line flowchart timeline with click-to-jump navigation, and
//! actionable leftover to-dos extracted from the thread.

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    spinner::Spinner,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::hub_view::{self, Hub};
use crate::i18n::{t, tf};
use crate::style::{
    AppButtonStyle as _, chrome_button, layout,
    size::{ICON, TEXT},
};
use crate::thread_map::{
    self, AnalysisSource, GoalStatus, MapNode, NodeKind, NodeStatus, ThreadMap, ThreadMapState,
    ThreadTodo, TodoSource,
};

use super::{Extension, Host, Manifest, Request, Surface, SurfaceContext, SurfaceView, empty_state};

#[derive(Default)]
pub struct ThreadMapExt;

impl Extension for ThreadMapExt {
    fn manifest(&self) -> &Manifest {
        static MANIFEST: Manifest = Manifest {
            id: "thread-map",
            name: "Thread map",
            icon: IconName::GitBranch,
            key: 'O',
        };
        &MANIFEST
    }

    fn build(
        &self,
        ctx: &SurfaceContext,
        host: Host,
        _window: &mut Window,
        cx: &mut App,
    ) -> Box<dyn Surface> {
        let ctx = ctx.clone();
        let hub = hub_view::hub(cx);
        Box::new(cx.new(|cx| ThreadMapSurface::new(ctx, host, hub, cx)))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LaneFilter {
    All,
    MainOnly,
    BranchesOnly,
}

pub struct ThreadMapSurface {
    host: Host,
    hub: Entity<Hub>,
    ctx: SurfaceContext,
    map: Option<ThreadMap>,
    state: ThreadMapState,
    /// `(thread_id, item_count, running)` for cheap dirty checking.
    fingerprint: Option<(u64, usize, bool)>,
    filter: LaneFilter,
    todos_expanded: bool,
    show_done_todos: bool,
    refining: bool,
    refine_error: Option<String>,
    _refine_task: Option<Task<()>>,
    _hub_sub: Subscription,
}

impl ThreadMapSurface {
    fn new(ctx: SurfaceContext, host: Host, hub: Entity<Hub>, cx: &mut Context<Self>) -> Self {
        let hub_sub = cx.observe(&hub, |this, _, cx| {
            this.sync_from_hub(false, cx);
        });
        let mut surface = Self {
            host,
            hub,
            ctx,
            map: None,
            state: ThreadMapState::default(),
            fingerprint: None,
            filter: LaneFilter::All,
            todos_expanded: true,
            show_done_todos: false,
            refining: false,
            refine_error: None,
            _refine_task: None,
            _hub_sub: hub_sub,
        };
        surface.sync_from_hub(true, cx);
        surface
    }

    fn sync_from_hub(&mut self, force: bool, cx: &mut Context<Self>) {
        let Some(thread_id) = self.ctx.active_thread else {
            if self.map.is_some() || self.fingerprint.is_some() {
                self.map = None;
                self.fingerprint = None;
                self.refine_error = None;
                cx.notify();
            }
            return;
        };

        let shared = self.hub.read(cx).shared();
        let borrowed = shared.borrow();
        let Some(thread) = borrowed.thread(thread_id) else {
            if self.map.is_some() {
                self.map = None;
                self.fingerprint = None;
                cx.notify();
            }
            return;
        };

        let running = borrowed.running.contains(&thread_id);
        let fp = (thread_id, thread.items.len(), running);
        if !force && self.fingerprint == Some(fp) {
            return;
        }

        let thread_switched = self.fingerprint.is_none_or(|(prev_id, _, _)| prev_id != thread_id);
        if thread_switched {
            self.state = thread_map::load_state(thread_id);
            self.refine_error = None;
            self.refining = false;
            self._refine_task = None;
            self.filter = LaneFilter::All;
        }

        // Prefer a fresh cached AI map when item_count still matches; otherwise
        // immediately compute the instant local map so the UI never blocks.
        let mut next = if let Some(cached) = self
            .state
            .ai_cache
            .as_ref()
            .filter(|c| c.thread_id == thread_id && c.item_count == thread.items.len())
        {
            cached.clone()
        } else {
            thread_map::analyze(thread, running)
        };
        drop(borrowed);

        thread_map::apply_state(&mut next, &self.state);
        self.map = Some(next);
        self.fingerprint = Some(fp);
        cx.notify();
    }

    fn trigger_ai_refine(&mut self, cx: &mut Context<Self>) {
        let Some(thread_id) = self.ctx.active_thread else { return };
        if self.refining {
            return;
        }

        let shared = self.hub.read(cx).shared();
        let borrowed = shared.borrow();
        let Some(thread) = borrowed.thread(thread_id).cloned() else { return };
        let running = borrowed.running.contains(&thread_id);
        drop(borrowed);

        self.refining = true;
        self.refine_error = None;
        cx.notify();

        self._refine_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { thread_map::refine_with_ai(&thread, running) })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.refining = false;
                if this.ctx.active_thread != Some(thread_id) {
                    return;
                }
                match result {
                    Ok(mut refined) => {
                        this.state.ai_cache = Some(refined.clone());
                        thread_map::save_state(thread_id, &this.state);
                        thread_map::apply_state(&mut refined, &this.state);
                        this.map = Some(refined);
                        this.refine_error = None;
                    }
                    Err(err) => {
                        this.refine_error = Some(err);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn toggle_todo_done(&mut self, todo_id: String, cx: &mut Context<Self>) {
        let Some(thread_id) = self.ctx.active_thread else { return };
        let Some(map) = self.map.as_mut() else { return };
        if let Some(todo) = map.todos.iter_mut().find(|t| t.id == todo_id) {
            todo.done = !todo.done;
            self.state.todo_done.insert(todo_id, todo.done);
            thread_map::save_state(thread_id, &self.state);
            cx.notify();
        }
    }

    fn dismiss_todo(&mut self, todo_id: String, cx: &mut Context<Self>) {
        let Some(thread_id) = self.ctx.active_thread else { return };
        let Some(map) = self.map.as_mut() else { return };
        if let Some(todo) = map.todos.iter_mut().find(|t| t.id == todo_id) {
            todo.dismissed = true;
            self.state.todo_dismissed.insert(todo_id);
            thread_map::save_state(thread_id, &self.state);
            cx.notify();
        }
    }

    fn dispatch_todo_to_agent(&self, todo: &ThreadTodo, window: &mut Window, cx: &mut App) {
        let Some(thread_id) = self.ctx.active_thread else { return };
        let prompt = format!(
            "请继续处理对话中遗留的这个事项（来源：Turn #{}）：\n- {}",
            todo.turn_ix + 1,
            todo.text
        );
        self.host
            .request(Request::SubmitToThread { thread_id, text: prompt }, window, cx);
    }

    fn dispatch_all_open_todos(&self, window: &mut Window, cx: &mut App) {
        let Some(thread_id) = self.ctx.active_thread else { return };
        let Some(map) = self.map.as_ref() else { return };
        let open: Vec<&ThreadTodo> = map
            .todos
            .iter()
            .filter(|t| !t.done && !t.dismissed)
            .collect();
        if open.is_empty() {
            return;
        }
        let bullets = open
            .iter()
            .map(|t| format!("- [Turn #{}] {}", t.turn_ix + 1, t.text))
            .collect::<Vec<_>>()
            .join("\n");
        let prompt = format!("请依次收尾处理当前对话中剩余的遗留事项：\n{bullets}");
        self.host
            .request(Request::SubmitToThread { thread_id, text: prompt }, window, cx);
    }

    fn jump_to_turn(&self, turn_ix: usize, window: &mut Window, cx: &mut App) {
        let Some(thread_id) = self.ctx.active_thread else { return };
        self.host
            .request(Request::JumpToTurn { thread_id, turn_ix }, window, cx);
    }

    fn open_file(&self, raw_path: &str, window: &mut Window, cx: &mut App) {
        let candidate = PathBuf::from(raw_path);
        let path = if crate::paths::is_any_absolute(&candidate) {
            candidate
        } else if let Some(root) = &self.ctx.project {
            crate::paths::remote_join(root, raw_path)
        } else {
            candidate
        };
        self.host.request(Request::OpenFile(path), window, cx);
    }
}

impl SurfaceView for ThreadMapSurface {
    fn set_context(&mut self, ctx: &SurfaceContext, _window: &mut Window, cx: &mut Context<Self>) {
        let thread_changed = self.ctx.active_thread != ctx.active_thread;
        let turn_changed = self.ctx.active_turn != ctx.active_turn;
        self.ctx = ctx.clone();
        if thread_changed {
            self.sync_from_hub(true, cx);
        } else if turn_changed {
            cx.notify();
        }
    }

    fn refresh(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.sync_from_hub(true, cx);
    }
}

impl Render for ThreadMapSurface {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();

        let Some(map) = self.map.clone() else {
            return empty_state(t("Open a conversation to see its goal, timeline, and to-dos."), cx)
                .into_any_element();
        };

        if map.nodes.is_empty() {
            return empty_state(
                t("Start chatting and the thread map will trace your goal, branches, and follow-ups here."),
                cx,
            )
            .into_any_element();
        }

        let has_branches = map.branch_count() > 0;
        let open_todos = map.open_todo_count();
        let active_turn = self.ctx.active_turn;

        // Visible nodes after optional lane filtering.
        let visible_nodes: Vec<MapNode> = map
            .nodes
            .iter()
            .filter(|n| match self.filter {
                LaneFilter::All => true,
                LaneFilter::MainOnly => n.lane == 0,
                LaneFilter::BranchesOnly => n.lane > 0 || n.kind == NodeKind::Converge,
            })
            .cloned()
            .collect();

        // Visible todos.
        let active_todos: Vec<ThreadTodo> = map
            .todos
            .iter()
            .filter(|t| !t.dismissed && (self.show_done_todos || !t.done))
            .cloned()
            .collect();
        let total_non_dismissed = map.todos.iter().filter(|t| !t.dismissed).count();
        let done_count = total_non_dismissed.saturating_sub(open_todos);

        div()
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.foreground)
            .text_size(TEXT)
            // ---- Top toolbar ----
            .child(self.render_header(&map, has_branches, cx))
            // ---- Optional AI error banner ----
            .when_some(self.refine_error.clone(), |this, err| {
                this.child(
                    div()
                        .mx(layout::SPACE_3)
                        .mt(layout::SPACE_2)
                        .px(layout::SPACE_2)
                        .py(px(6.))
                        .rounded(layout::RADIUS)
                        .bg(theme.danger.opacity(0.10))
                        .border_1()
                        .border_color(theme.danger.opacity(0.3))
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(Icon::new(IconName::CircleAlert).size(px(13.)))
                        .child(div().flex_1().min_w_0().child(err))
                        .child(
                            chrome_button("dismiss-ai-err")
                                .app_icon(IconName::X)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refine_error = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            // ---- Pinned Origin Goal Card ----
            .child(self.render_goal_card(&map, cx))
            // ---- Scrollable Branching/Converging Metro-Line Timeline ----
            .child(
                div()
                    .id("thread-map-timeline")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(layout::SPACE_3)
                    .py(layout::SPACE_2)
                    .flex()
                    .flex_col()
                    .child(self.render_timeline(&visible_nodes, has_branches, active_turn, cx)),
            )
            // ---- Docked Actionable To-dos Section ----
            .child(self.render_todos_section(
                &active_todos,
                open_todos,
                done_count,
                cx,
            ))
            .into_any_element()
    }
}

impl ThreadMapSurface {
    fn render_header(
        &self,
        map: &ThreadMap,
        has_branches: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let branch_count = map.branch_count();
        let stats = if branch_count > 0 {
            tf(
                "{turns} turns · {branches} branches",
                &[
                    ("turns", map.turn_count.to_string()),
                    ("branches", branch_count.to_string()),
                ],
            )
        } else {
            tf("{turns} turns", &[("turns", map.turn_count.to_string())])
        };

        let source_badge = match map.source {
            AnalysisSource::AiEnhanced => ("AI", theme.primary),
            AnalysisSource::Heuristic => (t("Live"), theme.muted_foreground),
        };

        let filter_pill = |id: &'static str, label: &'static str, mode: LaneFilter, cx: &mut Context<Self>| {
            let active = self.filter == mode;
            div()
                .id(id)
                .px(px(6.))
                .py(px(2.))
                .rounded(px(5.))
                .text_xs()
                .cursor_pointer()
                .bg(if active { theme.secondary } else { theme.transparent })
                .text_color(if active {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .hover(|s| s.bg(theme.secondary.opacity(0.6)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.filter = mode;
                    cx.notify();
                }))
                .child(t(label))
        };

        div()
            .flex_none()
            .h(px(38.))
            .px(layout::SPACE_3)
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded_full()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .bg(source_badge.1.opacity(0.14))
                            .text_color(source_badge.1)
                            .child(source_badge.0),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(stats),
                    ),
            )
            .when(has_branches, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .p(px(2.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme.border)
                        .child(filter_pill("tm-filter-all", "All", LaneFilter::All, cx))
                        .child(filter_pill("tm-filter-main", "Main", LaneFilter::MainOnly, cx))
                        .child(filter_pill("tm-filter-branch", "Branches", LaneFilter::BranchesOnly, cx)),
                )
            })
            .child(
                Button::new("tm-ai-refine")
                    .ghost()
                    .h(px(26.))
                    .px(px(8.))
                    .gap(px(4.))
                    .child(if self.refining {
                        Spinner::new().xsmall().into_any_element()
                    } else {
                        Icon::new(IconName::Brain)
                            .size(px(13.))
                            .text_color(theme.primary)
                            .into_any_element()
                    })
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .child(if self.refining { t("Analyzing…") } else { t("AI Organize") }),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.trigger_ai_refine(cx)))
                    .app_tooltip(t("Use AI to group turns, detect branches, and extract subtle to-dos")),
            )
            .child(
                chrome_button("tm-refresh")
                    .app_icon(IconName::RefreshCw)
                    .on_click(cx.listener(|this, _, _, cx| this.sync_from_hub(true, cx)))
                    .app_tooltip(t("Refresh")),
            )
    }

    fn render_goal_card(&self, map: &ThreadMap, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (status_label, status_color) = match map.root_goal.status {
            GoalStatus::InProgress => (t("In progress"), theme.primary),
            GoalStatus::Detoured => (t("On side branch"), theme.warning),
            GoalStatus::Converged => (t("Back on track"), theme.success),
            GoalStatus::Completed => (t("Completed"), theme.success),
        };
        let origin_turn = map.root_goal.origin_turn;
        let show_detail = !map.root_goal.detail.is_empty()
            && map.root_goal.detail != map.root_goal.title;

        div()
            .flex_none()
            .px(layout::SPACE_3)
            .pt(layout::SPACE_3)
            .pb(layout::SPACE_2)
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .child(
                div()
                    .id("tm-origin-goal")
                    .p(layout::SPACE_3)
                    .rounded(layout::RADIUS)
                    .bg(theme.secondary.opacity(0.45))
                    .border_1()
                    .border_color(status_color.opacity(0.35))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.secondary.opacity(0.75)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.jump_to_turn(origin_turn, window, cx);
                    }))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .size(px(7.))
                                            .rounded_full()
                                            .bg(theme.primary),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.muted_foreground)
                                            .child(t("ORIGINAL GOAL")),
                                    ),
                            )
                            .child(
                                div()
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded_full()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .bg(status_color.opacity(0.14))
                                    .text_color(status_color)
                                    .child(status_label),
                            ),
                    )
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .line_height(relative(1.35))
                            .child(map.root_goal.title.clone()),
                    )
                    .when(show_detail, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .line_height(relative(1.4))
                                .line_clamp(2)
                                .overflow_hidden()
                                .child(map.root_goal.detail.clone()),
                        )
                    }),
            )
    }

    fn render_timeline(
        &self,
        nodes: &[MapNode],
        has_branches: bool,
        active_turn: Option<usize>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let main_color = theme.primary;
        let branch_color: Hsla = theme.warning;
        let converge_color: Hsla = theme.success;

        // Rail geometry (pixels).
        let rail_w = if has_branches { px(42.) } else { px(22.) };
        let main_x = 10.0_f32;
        let branch_x = 28.0_f32;
        let dot_y = 18.0_f32;

        let rows = nodes.iter().enumerate().map(|(ix, node)| {
            let is_first = ix == 0;
            let is_last = ix + 1 == nodes.len();
            let next_node = nodes.get(ix + 1);
            let prev_node = ix.checked_sub(1).and_then(|p| nodes.get(p));

            let is_branch = node.lane > 0;
            let is_branch_start = node.kind == NodeKind::BranchStart;
            let is_converge = node.kind == NodeKind::Converge && node.converged_from_lane.is_some();

            // Does a side-branch rail enter the top of this row?
            let branch_enters_top = (is_branch && !is_branch_start)
                || is_converge
                || (is_branch_start && prev_node.is_some_and(|p| p.lane > 0));
            // Does a side-branch rail leave the bottom of this row?
            let branch_exits_bottom = is_branch
                && next_node.is_some_and(|n| {
                    n.lane > 0 || (n.kind == NodeKind::Converge && n.converged_from_lane.is_some())
                });

            let dot_x = if is_branch && has_branches { branch_x } else { main_x };
            let dot_size = match node.kind {
                NodeKind::Root => 11.0_f32,
                NodeKind::Converge | NodeKind::BranchStart | NodeKind::Blocker => 10.0_f32,
                _ => 8.0_f32,
            };
            let dot_color = match (node.status, node.kind) {
                (NodeStatus::Error, _) | (_, NodeKind::Blocker) => theme.danger,
                (_, NodeKind::Converge) => converge_color,
                (_, NodeKind::BranchStart | NodeKind::BranchStep) => branch_color,
                _ => main_color,
            };

            let is_active_view = active_turn
                .is_some_and(|t| t >= node.turn_start && t <= node.turn_end);

            let turn_range_label = if node.turn_start == node.turn_end {
                format!("#{}", node.turn_start + 1)
            } else {
                format!("#{}–#{}", node.turn_start + 1, node.turn_end + 1)
            };

            let kind_chip: Option<(String, Hsla)> = match node.kind {
                NodeKind::Root => Some((t("Start").to_string(), main_color)),
                NodeKind::BranchStart => {
                    let text = match &node.branch_label {
                        Some(l) if !l.is_empty() && l != &node.title => {
                            format!("{} · {l}", t("Branch"))
                        }
                        _ => t("Branch").to_string(),
                    };
                    Some((text, branch_color))
                }
                NodeKind::Converge => Some((t("Merged back").to_string(), converge_color)),
                NodeKind::Blocker => Some((t("Blocker").to_string(), theme.danger)),
                _ => None,
            };

            let jump_turn = node.turn_start;
            let node_id = node.id.clone();

            // ---- Metro-line graph column ----
            let mut rail = div()
                .relative()
                .flex_none()
                .w(rail_w)
                .self_stretch();

            // Main vertical rail (top half)
            if !is_first {
                rail = rail.child(
                    div()
                        .absolute()
                        .left(px(main_x - 1.0))
                        .top_0()
                        .h(px(dot_y))
                        .w(px(2.0))
                        .bg(if is_branch {
                            main_color.opacity(0.25)
                        } else {
                            main_color.opacity(0.55)
                        }),
                );
            }
            // Main vertical rail (bottom half)
            if !is_last {
                rail = rail.child(
                    div()
                        .absolute()
                        .left(px(main_x - 1.0))
                        .top(px(dot_y))
                        .bottom_0()
                        .w(px(2.0))
                        .bg(if is_branch && next_node.is_some_and(|n| n.lane > 0) {
                            main_color.opacity(0.25)
                        } else {
                            main_color.opacity(0.55)
                        }),
                );
            }

            if has_branches {
                // Branch vertical rail entering from top
                if branch_enters_top {
                    rail = rail.child(
                        div()
                            .absolute()
                            .left(px(branch_x - 1.0))
                            .top_0()
                            .h(px(dot_y))
                            .w(px(2.0))
                            .bg(branch_color.opacity(0.75)),
                    );
                }
                // Branch vertical rail exiting to bottom
                if branch_exits_bottom {
                    rail = rail.child(
                        div()
                            .absolute()
                            .left(px(branch_x - 1.0))
                            .top(px(dot_y))
                            .bottom_0()
                            .w(px(2.0))
                            .bg(branch_color.opacity(0.75)),
                    );
                }
                // Horizontal branch-out connector (main -> branch)
                if is_branch_start {
                    rail = rail.child(
                        div()
                            .absolute()
                            .left(px(main_x))
                            .top(px(dot_y - 1.0))
                            .w(px(branch_x - main_x))
                            .h(px(2.0))
                            .rounded_full()
                            .bg(branch_color.opacity(0.85)),
                    );
                    // Tiny junction dot on main rail
                    rail = rail.child(
                        div()
                            .absolute()
                            .left(px(main_x - 3.0))
                            .top(px(dot_y - 3.0))
                            .size(px(6.0))
                            .rounded_full()
                            .bg(branch_color),
                    );
                }
                // Horizontal merge-back connector (branch -> main)
                if is_converge {
                    rail = rail.child(
                        div()
                            .absolute()
                            .left(px(main_x))
                            .top(px(dot_y - 1.0))
                            .w(px(branch_x - main_x))
                            .h(px(2.0))
                            .rounded_full()
                            .bg(converge_color.opacity(0.85)),
                    );
                }
            }

            // The node dot itself
            let dot = if node.kind == NodeKind::BranchStart {
                div()
                    .absolute()
                    .left(px(dot_x - dot_size / 2.0))
                    .top(px(dot_y - dot_size / 2.0))
                    .size(px(dot_size))
                    .rounded_full()
                    .bg(theme.background)
                    .border_2()
                    .border_color(dot_color)
            } else {
                div()
                    .absolute()
                    .left(px(dot_x - dot_size / 2.0))
                    .top(px(dot_y - dot_size / 2.0))
                    .size(px(dot_size))
                    .rounded_full()
                    .bg(dot_color)
                    .border_2()
                    .border_color(theme.background)
            };
            rail = rail.child(dot);

            // ---- Node card ----
            let file_chips: Vec<AnyElement> = node
                .touched_files
                .iter()
                .enumerate()
                .map(|(f_ix, file)| {
                    let file_owned = file.clone();
                    let chip_id = SharedString::from(format!("tm-file-{node_id}-{f_ix}"));
                    div()
                        .id(chip_id)
                        .px(px(6.))
                        .py(px(1.))
                        .rounded(px(4.))
                        .bg(theme.secondary.opacity(0.75))
                        .border_1()
                        .border_color(theme.border.opacity(0.6))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .hover(|s| s.text_color(theme.foreground).bg(theme.secondary))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(3.))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.open_file(&file_owned, window, cx);
                        }))
                        .child(Icon::new(IconName::FileText).size(px(10.)))
                        .child(thread_map::short_file_label(file))
                        .into_any_element()
                })
                .collect();

            let card_bg = if is_active_view {
                dot_color.opacity(0.09)
            } else if is_branch {
                branch_color.opacity(0.04)
            } else {
                theme.transparent
            };

            let card_border = if is_active_view {
                dot_color.opacity(0.65)
            } else if is_branch {
                branch_color.opacity(0.25)
            } else {
                theme.border.opacity(0.55)
            };

            div()
                .flex()
                .items_stretch()
                .min_w_0()
                .child(rail)
                .child(
                    div()
                        .id(SharedString::from(format!("tm-node-{node_id}")))
                        .flex_1()
                        .min_w_0()
                        .my(px(4.))
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(layout::RADIUS)
                        .bg(card_bg)
                        .border_1()
                        .border_color(card_border)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.secondary.opacity(0.55)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.jump_to_turn(jump_turn, window, cx);
                        }))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        // Meta row
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.))
                                        .min_w_0()
                                        .when_some(kind_chip, |this, (label, color)| {
                                            this.child(
                                                div()
                                                    .px(px(5.))
                                                    .py(px(1.))
                                                    .rounded(px(4.))
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .bg(color.opacity(0.14))
                                                    .text_color(color)
                                                    .overflow_hidden()
                                                    .text_ellipsis()
                                                    .whitespace_nowrap()
                                                    .child(label),
                                            )
                                        })
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(turn_range_label),
                                        )
                                        .when_some(node.duration_ms.filter(|&ms| ms >= 1000), |this, ms| {
                                            this.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground.opacity(0.75))
                                                    .child(format_duration(ms)),
                                            )
                                        }),
                                )
                                .child(match node.status {
                                    NodeStatus::Active => Spinner::new().xsmall().into_any_element(),
                                    NodeStatus::Error => Icon::new(IconName::CircleAlert)
                                        .size(px(13.))
                                        .text_color(theme.danger)
                                        .into_any_element(),
                                    NodeStatus::Pending => Icon::new(IconName::CircleDot)
                                        .size(px(13.))
                                        .text_color(theme.warning)
                                        .into_any_element(),
                                    NodeStatus::Done => div().into_any_element(),
                                }),
                        )
                        // Title
                        .child(
                            div()
                                .text_size(rems(0.92))
                                .font_weight(if is_active_view || node.kind == NodeKind::Root {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .text_color(theme.foreground)
                                .line_height(relative(1.35))
                                .line_clamp(2)
                                .overflow_hidden()
                                .child(node.title.clone()),
                        )
                        // Summary
                        .when(!node.summary.is_empty(), |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .line_height(relative(1.4))
                                    .line_clamp(2)
                                    .overflow_hidden()
                                    .child(node.summary.clone()),
                            )
                        })
                        // Touched files
                        .when(!file_chips.is_empty(), |this| {
                            this.child(
                                div()
                                    .pt(px(2.))
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(4.))
                                    .children(file_chips),
                            )
                        }),
                )
        });

        div().flex().flex_col().children(rows)
    }

    fn render_todos_section(
        &self,
        todos: &[ThreadTodo],
        open_count: usize,
        done_count: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();

        div()
            .flex_none()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.25))
            .flex()
            .flex_col()
            // Section header
            .child(
                div()
                    .h(px(34.))
                    .px(layout::SPACE_3)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .id("tm-todos-toggle")
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.todos_expanded = !this.todos_expanded;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(if self.todos_expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(px(13.))
                                .text_color(theme.muted_foreground),
                            )
                            .child(
                                Icon::new(IconName::ListTodo)
                                    .size(ICON)
                                    .text_color(if open_count > 0 {
                                        theme.primary
                                    } else {
                                        theme.muted_foreground
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t("Follow-up To-dos")),
                            )
                            .when(open_count > 0, |this| {
                                this.child(
                                    div()
                                        .px(px(6.))
                                        .py(px(1.))
                                        .rounded_full()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .bg(theme.primary.opacity(0.15))
                                        .text_color(theme.primary)
                                        .child(open_count.to_string()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .when(done_count > 0 && self.todos_expanded, |this| {
                                let label = if self.show_done_todos {
                                    t("Hide done")
                                } else {
                                    t("Show done")
                                };
                                this.child(
                                    div()
                                        .id("tm-toggle-done-todos")
                                        .px(px(6.))
                                        .py(px(2.))
                                        .rounded(px(4.))
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .cursor_pointer()
                                        .hover(|s| s.text_color(theme.foreground).bg(theme.secondary))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_done_todos = !this.show_done_todos;
                                            cx.notify();
                                        }))
                                        .child(label),
                                )
                            })
                            .when(open_count >= 2 && self.todos_expanded, |this| {
                                this.child(
                                    Button::new("tm-run-all-todos")
                                        .ghost()
                                        .h(px(22.))
                                        .px(px(6.))
                                        .gap(px(4.))
                                        .child(Icon::new(IconName::Play).size(px(11.)).text_color(theme.primary))
                                        .child(div().text_xs().text_color(theme.primary).child(t("Run all")))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.dispatch_all_open_todos(window, cx);
                                        }))
                                        .app_tooltip(t("Ask the agent to resolve all open follow-ups")),
                                )
                            }),
                    ),
            )
            // Todo list body
            .when(self.todos_expanded, |this| {
                if todos.is_empty() {
                    this.child(
                        div()
                            .px(layout::SPACE_3)
                            .pb(layout::SPACE_3)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(t("No open follow-up items detected.")),
                    )
                } else {
                    let rows = todos.iter().map(|todo| self.render_todo_row(todo, cx));
                    this.child(
                        div()
                            .id("tm-todos-list")
                            .max_h(px(210.))
                            .overflow_y_scroll()
                            .px(layout::SPACE_3)
                            .pb(layout::SPACE_2)
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .children(rows),
                    )
                }
            })
    }

    fn render_todo_row(&self, todo: &ThreadTodo, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let todo_id_toggle = todo.id.clone();
        let todo_id_dismiss = todo.id.clone();
        let todo_for_send = todo.clone();
        let turn_ix = todo.turn_ix;
        let done = todo.done;

        let (src_label, src_color) = match todo.source {
            TodoSource::Plan => (t("Plan"), theme.primary),
            TodoSource::AiExtracted => ("AI", theme.primary),
            TodoSource::UnresolvedError => (t("Error"), theme.danger),
            TodoSource::PendingQuestion => (t("Pending"), theme.warning),
            TodoSource::Explicit => (t("Follow-up"), theme.muted_foreground),
            TodoSource::Manual => (t("Note"), theme.muted_foreground),
        };

        div()
            .id(SharedString::from(format!("tm-todo-{}", todo.id)))
            .px(px(8.))
            .py(px(6.))
            .rounded(px(6.))
            .bg(theme.background.opacity(if done { 0.45 } else { 0.9 }))
            .border_1()
            .border_color(theme.border.opacity(0.55))
            .flex()
            .items_start()
            .gap(px(8.))
            // Checkbox
            .child(
                div()
                    .id(SharedString::from(format!("tm-todo-chk-{}", todo.id)))
                    .pt(px(1.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_todo_done(todo_id_toggle.clone(), cx);
                    }))
                    .child(
                        Icon::new(if done {
                            IconName::CircleCheck
                        } else {
                            IconName::Circle
                        })
                        .size(px(14.))
                        .text_color(if done {
                            theme.success
                        } else {
                            theme.muted_foreground
                        }),
                    ),
            )
            // Text + source + turn jump
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .text_xs()
                            .line_height(relative(1.4))
                            .text_color(if done {
                                theme.muted_foreground
                            } else {
                                theme.foreground
                            })
                            .when(done, |d| d.line_through())
                            .child(todo.text.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .px(px(5.))
                                    .py(px(0.5))
                                    .rounded(px(4.))
                                    .text_xs()
                                    .bg(src_color.opacity(0.12))
                                    .text_color(src_color)
                                    .child(src_label),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("tm-todo-jump-{}", todo.id)))
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(theme.primary))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.jump_to_turn(turn_ix, window, cx);
                                    }))
                                    .child(format!("Turn #{}", turn_ix + 1)),
                            ),
                    ),
            )
            // Agentic actions
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .when(!done, |this| {
                        this.child(
                            Button::new(SharedString::from(format!("tm-todo-send-{}", todo.id)))
                                .ghost()
                                .size(px(22.))
                                .w(px(22.))
                                .h(px(22.))
                                .p_0()
                                .app_icon(IconName::Send)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.dispatch_todo_to_agent(&todo_for_send, window, cx);
                                }))
                                .app_tooltip(t("Send to agent to resolve")),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("tm-todo-dismiss-{}", todo.id)))
                            .ghost()
                            .size(px(22.))
                            .w(px(22.))
                            .h(px(22.))
                            .p_0()
                            .app_icon(IconName::X)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dismiss_todo(todo_id_dismiss.clone(), cx);
                            }))
                            .app_tooltip(t("Dismiss")),
                    ),
            )
            .into_any_element()
    }
}

fn format_duration(ms: u64) -> String {
    let secs = (ms + 500) / 1000;
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, (secs % 3600) / 60),
    }
}
