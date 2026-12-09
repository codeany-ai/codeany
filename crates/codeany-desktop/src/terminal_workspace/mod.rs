//! Termany-style Terminal workspace mode:
//! - Left sidebar: hierarchical folder/page tree organizing terminal pages.
//! - Top header: browser-style tab strip for the active page + split/zoom controls.
//! - Main canvas: recursive binary split-pane layout of live PTY terminals.

pub use codeany_core::terminal_model as model;
mod sidebar;
mod canvas;

mod ui {
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{
    i18n::tf,
    pty_host::{MuxMeta, detect_agent_from_text, kill_mux_session_async},
    style::{layout, size::TEXT},
    terminal::{TerminalExited, TerminalMetaChanged, TerminalOpenUrl, TerminalTitleChanged, TerminalView},
};

pub use super::model::{FocusDirection, PaneDropZone, SplitAxis};
use super::model::{
    FloatingPane, PaneNode, TerminalPage, TerminalTab, TerminalWorkspaceStore, WorkspaceTerminals,
};

actions!(
    terminal_workspace,
    [
        SplitPaneRight,
        SplitPaneDown,
        CloseTerminalTab,
        ToggleZoomPane,
        FocusNextPane,
        FocusPrevPane,
        FocusPaneLeft,
        FocusPaneRight,
        FocusPaneUp,
        FocusPaneDown,
        EqualizePanes,
        NewTerminalPage,
    ]
);

pub(crate) struct LivePane {
    pub(crate) terminal: Result<Entity<TerminalView>, String>,
    pub(crate) title: SharedString,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) agent: Option<String>,
    pub(crate) status: Option<String>,
    pub(crate) status_kind: Option<String>,
    pub(crate) exited: bool,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone)]
pub(crate) struct SplitDividerDrag {
    pub(crate) split_id: String,
    pub(crate) axis: SplitAxis,
}

impl Render for SplitDividerDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

#[derive(Clone)]
pub(crate) struct DraggedPage {
    pub(crate) page_id: String,
    pub(crate) title: SharedString,
    pub(crate) agent: Option<String>,
}

impl Render for DraggedPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let glyph: AnyElement = if let Some(agent) = self.agent.as_deref() {
            crate::agent_icons::agent_icon(agent, px(15.), cx)
        } else {
            crate::icons::terminal()
                .size(px(15.))
                .text_color(theme.muted_foreground)
                .into_any_element()
        };
        div()
            .h(px(32.))
            .max_w(px(220.))
            .px_3()
            .rounded(px(10.))
            .bg(theme.popover.opacity(0.95))
            .border_1()
            .border_color(theme.primary.opacity(0.45))
            .shadow_lg()
            .flex()
            .items_center()
            .gap_2()
            .text_size(TEXT)
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(glyph)
            .child(div().min_w_0().truncate().child(self.title.clone()))
    }
}

#[derive(Clone)]
pub(crate) struct DraggedTab {
    pub(crate) page_id: String,
    pub(crate) tab_id: String,
    pub(crate) title: SharedString,
    pub(crate) agent: Option<String>,
}

impl Render for DraggedTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let glyph: AnyElement = if let Some(agent) = self.agent.as_deref() {
            crate::agent_icons::agent_icon(agent, px(15.), cx)
        } else {
            crate::icons::terminal()
                .size(px(15.))
                .text_color(theme.muted_foreground)
                .into_any_element()
        };
        div()
            .h(layout::CONTROL)
            .max_w(px(210.))
            .px_2p5()
            .rounded(px(8.))
            .bg(theme.background.opacity(0.96))
            .border_1()
            .border_color(theme.primary.opacity(0.45))
            .shadow_lg()
            .flex()
            .items_center()
            .gap_2()
            .text_size(TEXT)
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(glyph)
            .child(div().min_w_0().truncate().child(self.title.clone()))
    }
}

#[derive(Clone)]
pub(crate) struct DraggedPane {
    pub(crate) page_id: String,
    pub(crate) tab_id: String,
    pub(crate) pane_id: String,
    pub(crate) title: SharedString,
    pub(crate) path_suffix: Option<SharedString>,
    pub(crate) agent: Option<String>,
}

impl Render for DraggedPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let glyph: AnyElement = if let Some(agent) = self.agent.as_deref() {
            crate::agent_icons::agent_icon(agent, px(15.), cx)
        } else {
            crate::icons::terminal()
                .size(px(15.))
                .text_color(theme.muted_foreground)
                .into_any_element()
        };
        div()
            .w(px(250.))
            .h(px(36.))
            .px_3()
            .rounded(px(10.))
            .bg(theme.background.opacity(0.96))
            .border_1()
            .border_color(theme.primary.opacity(0.55))
            .shadow_xl()
            .flex()
            .items_center()
            .gap_2()
            .text_size(TEXT)
            .child(glyph)
            .child(
                div()
                    .when(self.path_suffix.is_some(), |d| d.flex_none().max_w(px(130.)))
                    .when(self.path_suffix.is_none(), |d| d.flex_1().min_w_0())
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(self.title.clone()),
            )
            .when_some(self.path_suffix.clone(), |row, path| {
                row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(path),
                )
            })
    }
}

#[derive(Clone)]
pub(crate) struct FloatingPaneDrag {
    pub(crate) pane_id: String,
    pub(crate) grab_offset: Rc<std::cell::Cell<Point<Pixels>>>,
}

impl Render for FloatingPaneDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FloatingResizeEdge {
    Right,
    Bottom,
    BottomRight,
    Left,
    BottomLeft,
}

#[derive(Clone)]
pub(crate) struct FloatingPaneResize {
    pub(crate) pane_id: String,
    pub(crate) edge: FloatingResizeEdge,
}

impl Render for FloatingPaneResize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

pub struct TerminalWorkspace {
    pub(crate) store: TerminalWorkspaceStore,
    pub(crate) workspace_id: Option<String>,
    pub(crate) machine: Option<String>,
    pub(crate) default_cwd: Option<PathBuf>,
    pub(crate) panes: HashMap<String, LivePane>,
    /// Live metadata for all background mux sessions on the active device
    /// (including panes on pages/tabs not attached in this window yet).
    pub(crate) pane_meta: HashMap<String, MuxMeta>,
    pub(crate) renaming_node: Option<(String, Entity<InputState>)>,
    _node_rename_sub: Option<Subscription>,
    pub(crate) renaming_tab: Option<(String, String, Entity<InputState>)>,
    _tab_rename_sub: Option<Subscription>,
    pub(crate) sidebar_scroll: ScrollHandle,
    pub(crate) split_bounds: Rc<RefCell<HashMap<String, Bounds<Pixels>>>>,
    pub(crate) page_bounds: Rc<RefCell<HashMap<String, Bounds<Pixels>>>>,
    pub(crate) tab_bounds: Rc<RefCell<HashMap<String, Bounds<Pixels>>>>,
    pub(crate) pane_bounds: Rc<RefCell<HashMap<String, Bounds<Pixels>>>>,
    pub(crate) canvas_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    pub(crate) dragging_page: Option<String>,
    pub(crate) dragging_tab: Option<String>,
    pub(crate) dragging_pane: Option<String>,
    pub(crate) active_split_drag: Option<String>,
    pub(crate) pane_drop_target: Option<(String, PaneDropZone)>,
    save_task: Option<Task<()>>,
    last_store_json: String,
    last_remote_layout_json: HashMap<String, String>,
    _external_sync_task: Option<Task<()>>,
    focus_handle: FocusHandle,
}

#[derive(Clone, Debug)]
pub struct TerminalTabSummary {
    pub page_id: String,
    pub tab_id: String,
    pub title: SharedString,
    pub rename_seed: String,
    pub pane_ids: Vec<String>,
    pub focused_pane: String,
    pub has_waiting: bool,
    pub has_working: bool,
}

#[derive(Clone, Debug)]
pub enum TerminalWorkspaceEvent {
    /// Open or focus this terminal tab in the workspace's unified top tab bar.
    OpenTab(String),
    /// These terminal tabs were permanently deleted from the sidebar.
    TabsRemoved(Vec<String>),
    OpenUrl { machine: Option<String>, url: String },
}

impl EventEmitter<TerminalWorkspaceEvent> for TerminalWorkspace {}

impl Focusable for TerminalWorkspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalWorkspace {
    pub fn new(
        workspace_id: Option<String>,
        machine: Option<String>,
        default_cwd: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = TerminalWorkspaceStore::load();
        let last_store_json = serde_json::to_string(&store).unwrap_or_default();
        let sync_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(1000)).await;
                let Ok((machine, ws_id, pending_save)) = this.read_with(cx, |this, _| {
                    (this.machine.clone(), this.workspace_id.clone(), this.save_task.is_some())
                }) else {
                    break;
                };

                // Poll headless `terminal.sessions` (local daemon or remote VPS)
                // AND layout sync (local DB for CLI edits, or remote `terminal.layout.get`).
                let (sessions, local_disk, remote_layout) = crate::agl_bridge::runtime()
                    .spawn({
                        let machine = machine.clone();
                        let ws_id = ws_id.clone();
                        async move {
                            let sessions: Option<Vec<MuxMeta>> = if machine.is_none() && cfg!(unix) {
                                Some(crate::pty_host::list_mux_sessions_remote().await)
                            } else {
                                let backend = crate::agl_bridge::backend_for(
                                    machine.as_deref(),
                                    crate::sync::SERVICE,
                                );
                                backend
                                    .call("terminal.sessions", serde_json::json!({}))
                                    .await
                                    .ok()
                                    .and_then(|v| serde_json::from_value(v["sessions"].clone()).ok())
                            };

                            let remote_layout: Option<(String, WorkspaceTerminals, String)> =
                                if machine.is_some() && !pending_save {
                                    let backend = crate::agl_bridge::backend_for(
                                        machine.as_deref(),
                                        crate::sync::SERVICE,
                                    );
                                    backend
                                        .call(
                                            "terminal.layout.get",
                                            serde_json::json!({ "workspace": ws_id }),
                                        )
                                        .await
                                        .ok()
                                        .and_then(|v| {
                                            let key = v["workspace"].as_str()?.to_string();
                                            let mut layout: WorkspaceTerminals =
                                                serde_json::from_value(v["layout"].clone()).ok()?;
                                            layout.ensure_valid();
                                            let raw = serde_json::to_string(&layout).ok()?;
                                            Some((key, layout, raw))
                                        })
                                } else {
                                    None
                                };

                            let local_disk = if machine.is_none() && !pending_save {
                                tokio::task::spawn_blocking(|| {
                                    let loaded = TerminalWorkspaceStore::load();
                                    let raw = serde_json::to_string(&loaded).unwrap_or_default();
                                    (loaded, raw)
                                })
                                .await
                                .ok()
                            } else {
                                None
                            };

                            (sessions, local_disk, remote_layout)
                        }
                    })
                    .await
                    .unwrap_or((None, None, None));

                let ok = this.update(cx, |this, cx| {
                    let mut changed = false;

                    if let Some(sessions) = sessions {
                        let next_meta: HashMap<String, MuxMeta> =
                            sessions.into_iter().map(|m| (m.id.clone(), m)).collect();
                        let visibly_changed = next_meta.len() != this.pane_meta.len()
                            || next_meta.iter().any(|(id, meta)| {
                                this.pane_meta
                                    .get(id)
                                    .is_none_or(|old| !mux_meta_visibly_equal(old, meta))
                            });
                        if visibly_changed {
                            // Propagate fresh status/agent/cwd metadata to attached panes too.
                            let cwd_updates: Vec<(String, Option<String>)> = next_meta
                                .iter()
                                .map(|(id, meta)| (id.clone(), meta.cwd.clone()))
                                .collect();
                            for (id, meta) in &next_meta {
                                if let Some(live) = this.panes.get_mut(id) {
                                    if let Some(t) = meta.title.as_deref().filter(|s| !s.is_empty()) {
                                        live.title = t.to_string().into();
                                    }
                                    if meta.agent.is_some() {
                                        live.agent = meta.agent.clone();
                                    }
                                    live.status = meta.status.clone();
                                    live.status_kind = meta.status_kind.clone();
                                    live.exited = meta.exited;
                                }
                            }
                            this.pane_meta = next_meta;
                            for (id, cwd) in cwd_updates {
                                this.sync_pane_cwd(&id, cwd.as_deref(), cx);
                            }
                            changed = true;
                        } else {
                            this.pane_meta = next_meta;
                        }
                    }

                    if let Some((loaded, raw)) = local_disk {
                        if this.save_task.is_none()
                            && this.machine.is_none()
                            && raw != this.last_store_json
                        {
                            this.store = loaded;
                            this.last_store_json = raw;
                            // Defer pane spawning to `render_canvas` / `activate` so hidden
                            // workspaces (Chats mode or Editor windows) never attach invisible
                            // 80x24 views to live PTY sessions.
                            changed = true;
                        }
                    }

                    if let Some((key, layout, raw)) = remote_layout {
                        let same_target = this.machine == machine
                            && TerminalWorkspaceStore::workspace_key(this.workspace_id.as_deref()) == key;
                        if same_target
                            && this.save_task.is_none()
                            && !layout.pages.is_empty()
                            && this.last_remote_layout_json.get(&key).map(String::as_str) != Some(raw.as_str())
                        {
                            this.last_remote_layout_json.insert(key.clone(), raw);
                            this.store.workspaces.insert(key, layout);
                            this.last_store_json = serde_json::to_string(&this.store).unwrap_or_default();
                            changed = true;
                        }
                    }

                    if changed {
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        });
        Self {
            store,
            workspace_id,
            machine,
            default_cwd,
            panes: HashMap::new(),
            pane_meta: HashMap::new(),
            renaming_node: None,
            _node_rename_sub: None,
            renaming_tab: None,
            _tab_rename_sub: None,
            sidebar_scroll: ScrollHandle::new(),
            split_bounds: Rc::new(RefCell::new(HashMap::new())),
            page_bounds: Rc::new(RefCell::new(HashMap::new())),
            tab_bounds: Rc::new(RefCell::new(HashMap::new())),
            pane_bounds: Rc::new(RefCell::new(HashMap::new())),
            canvas_bounds: Rc::new(RefCell::new(None)),
            dragging_page: None,
            dragging_tab: None,
            dragging_pane: None,
            active_split_drag: None,
            pane_drop_target: None,
            save_task: None,
            last_store_json,
            last_remote_layout_json: HashMap::new(),
            _external_sync_task: Some(sync_task),
            focus_handle: cx.focus_handle(),
        }
    }

    pub(crate) fn workspace_key(&self) -> String {
        TerminalWorkspaceStore::workspace_key(self.workspace_id.as_deref())
    }

    pub(crate) fn current_workspace(&self) -> Option<&WorkspaceTerminals> {
        self.store.workspace(self.workspace_id.as_deref())
    }

    pub(crate) fn current_workspace_mut(&mut self) -> &mut WorkspaceTerminals {
        self.store.workspace_mut(self.workspace_id.as_deref())
    }

    pub fn sync_workspace_context(
        &mut self,
        workspace_id: Option<String>,
        machine: Option<String>,
        default_cwd: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let changed = self.workspace_id != workspace_id || self.machine != machine;
        self.workspace_id = workspace_id;
        self.machine = machine;
        self.default_cwd = default_cwd;
        if changed {
            self.finish_node_rename(false, cx);
            self.finish_tab_rename(false, cx);
            cx.notify();
        }
    }

    /// Whether any live (non-exited) terminal is running in the current workspace.
    pub fn has_running_terminals(&self) -> bool {
        let Some(ws) = self.current_workspace() else {
            return false;
        };
        let mut live_ids = HashSet::new();
        for page in &ws.pages {
            let mut ids = Vec::new();
            page.collect_subtree_pane_ids(&mut ids);
            live_ids.extend(ids);
        }
        live_ids.iter().any(|id| self.is_pane_running(id))
    }

    pub(crate) fn is_pane_running(&self, pane_id: &str) -> bool {
        if let Some(p) = self.panes.get(pane_id) {
            return p.terminal.is_ok() && !p.exited;
        }
        self.pane_meta.get(pane_id).is_some_and(|m| !m.exited)
    }

    pub(crate) fn pane_status_kind(&self, pane_id: &str) -> Option<&str> {
        self.panes
            .get(pane_id)
            .and_then(|p| p.status_kind.as_deref())
            .or_else(|| {
                self.pane_meta
                    .get(pane_id)
                    .and_then(|m| m.status_kind.as_deref())
            })
    }

    /// Highest-priority status across all panes in this page, matching Chats'
    /// status dot priority: `waiting` > `working` > `error` > `done` > `None` (idle).
    pub(crate) fn page_status_kind(&self, page_id: &str) -> Option<&'static str> {
        let page = self.current_workspace()?.find_page(page_id)?;
        let ids = page.own_pane_ids();
        if ids.iter().any(|id| self.pane_status_kind(id) == Some("waiting")) {
            return Some("waiting");
        }
        if ids.iter().any(|id| self.pane_status_kind(id) == Some("working")) {
            return Some("working");
        }
        if ids.iter().any(|id| self.pane_status_kind(id) == Some("error")) {
            return Some("error");
        }
        if ids.iter().any(|id| self.pane_status_kind(id) == Some("done")) {
            return Some("done");
        }
        None
    }

    pub(crate) fn tab_status_kind(&self, tab: &TerminalTab) -> Option<&'static str> {
        let ids = tab.all_pane_ids();
        if ids.iter().any(|id| self.pane_status_kind(id) == Some("waiting")) {
            return Some("waiting");
        }
        if ids.iter().any(|id| self.pane_status_kind(id) == Some("working")) {
            return Some("working");
        }
        if ids.iter().any(|id| self.pane_status_kind(id) == Some("error")) {
            return Some("error");
        }
        if ids.iter().any(|id| self.pane_status_kind(id) == Some("done")) {
            return Some("done");
        }
        None
    }

    pub(crate) fn tab_primary_agent(&self, tab: &TerminalTab) -> Option<String> {
        self.pane_agent(&tab.focused_pane)
    }

    pub fn has_tab(&self, tab_id: &str) -> bool {
        self.current_workspace()
            .is_some_and(|ws| ws.contains_tab(tab_id))
    }

    pub fn tab_summary(&self, tab_id: &str) -> Option<TerminalTabSummary> {
        let (page, _, tab) = self.current_workspace()?.find_tab(tab_id)?;
        let title = self.tab_display_title(tab);
        let rename_seed = tab
            .title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| title.to_string());
        let pane_ids = tab.all_pane_ids();
        let has_waiting = pane_ids
            .iter()
            .any(|pid| self.pane_status_kind(pid) == Some("waiting"));
        let has_working = pane_ids
            .iter()
            .any(|pid| self.pane_status_kind(pid) == Some("working"));
        Some(TerminalTabSummary {
            page_id: page.id.clone(),
            tab_id: tab.id.clone(),
            title,
            rename_seed,
            pane_ids,
            focused_pane: tab.focused_pane.clone(),
            has_waiting,
            has_working,
        })
    }

    /// All terminal tabs in the current workspace for Search Palette (`⌘K`).
    /// Returns `(tab_id, tab_title, group_name, cwd)`.
    pub fn all_tabs_for_search(&self) -> Vec<(String, String, Option<String>, Option<PathBuf>)> {
        let Some(ws) = self.current_workspace() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for page in &ws.pages {
            let group = self.page_group_title(page).to_string();
            for tab in &page.tabs {
                let title = self.tab_display_title(tab).to_string();
                let cwd = self
                    .live_pane_cwd(&tab.focused_pane)
                    .or_else(|| page.cwd.clone());
                out.push((tab.id.clone(), title, Some(group.clone()), cwd));
            }
        }
        out
    }

    pub(crate) fn page_group_title(&self, page: &TerminalPage) -> SharedString {
        if page.has_custom_name() {
            return SharedString::from(page.name.clone());
        }
        if let Some(dir) = page.cwd.as_deref() {
            let label = crate::threads::project_label(dir);
            if !label.is_empty() {
                return SharedString::from(label);
            }
        }
        SharedString::from(page.name.clone())
    }

    pub(crate) fn pane_agent(&self, pane_id: &str) -> Option<String> {
        if let Some(live) = self.panes.get(pane_id) {
            return live
                .agent
                .clone()
                .or_else(|| detect_agent_from_text(&live.title).map(str::to_string));
        }
        let meta = self.pane_meta.get(pane_id)?;
        meta.agent.clone().or_else(|| {
            meta.title
                .as_deref()
                .and_then(detect_agent_from_text)
                .map(str::to_string)
        })
    }

    /// `(machine, cwd)` for the active terminal pane/page, used by the right-side Surfaces panel.
    pub fn active_location(&self) -> (Option<String>, Option<PathBuf>) {
        let dir = self
            .current_workspace()
            .and_then(WorkspaceTerminals::active_page)
            .and_then(|page| {
                page.active_tab()
                    .and_then(|tab| self.live_pane_cwd(&tab.focused_pane))
                    .or_else(|| page.cwd.clone())
            })
            .or_else(|| self.resolved_default_cwd());
        (self.machine.clone(), dir)
    }

    pub(crate) fn clear_stale_drag_state(&mut self, cx: &App) {
        if !cx.has_active_drag() {
            self.dragging_page = None;
            self.dragging_tab = None;
            self.dragging_pane = None;
            self.active_split_drag = None;
            self.pane_drop_target = None;
        }
    }

    /// Default home directory for newly created terminal pages (`~` locally,
    /// `None` remotely so the remote PTY starts in `$HOME`).
    fn resolved_home_cwd(&self) -> Option<PathBuf> {
        if self.machine.is_some() {
            return None;
        }
        let home = crate::paths::user_home();
        home.is_dir().then_some(home)
    }

    fn resolved_default_cwd(&self) -> Option<PathBuf> {
        if self.machine.is_some() {
            return self.default_cwd.clone();
        }
        self.default_cwd
            .clone()
            .filter(|p| p.is_dir())
            .or_else(|| {
                let home = crate::paths::user_home();
                home.is_dir().then_some(home)
            })
    }

    pub(crate) fn save_now(&mut self) {
        self.save_task = None;
        self.last_store_json = serde_json::to_string(&self.store).unwrap_or_default();
        self.store.save();
        self.push_remote_layout();
    }

    pub(crate) fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(250)).await;
            let _ = this.update(cx, |this, _| {
                this.last_store_json = serde_json::to_string(&this.store).unwrap_or_default();
                this.store.save();
                this.push_remote_layout();
                this.save_task = None;
            });
        }));
    }

    /// When viewing a remote device/VPS workspace, replicate the active layout
    /// to that host's headless `sync` service so other desktops and mobile share it.
    fn push_remote_layout(&mut self) {
        let Some(machine) = self.machine.clone() else {
            return;
        };
        let key = self.workspace_key();
        let Some(layout) = self.store.workspaces.get(&key).cloned() else {
            return;
        };
        let raw = serde_json::to_string(&layout).unwrap_or_default();
        self.last_remote_layout_json.insert(key.clone(), raw);
        let ws_id = self.workspace_id.clone();
        crate::agl_bridge::runtime().spawn(async move {
            let backend = crate::agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE);
            let _ = backend
                .call(
                    "terminal.layout.put",
                    serde_json::json!({ "workspace": ws_id, "layout": layout }),
                )
                .await;
        });
    }

    // ---- PTY lifecycle ------------------------------------------------------

    pub(crate) fn ensure_pane_spawned(
        &mut self,
        pane_id: &str,
        cwd: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.panes.contains_key(pane_id) {
            return;
        }
        self.spawn_pane(pane_id.to_string(), cwd, false, cx);
    }

    pub(crate) fn restart_pane(
        &mut self,
        pane_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cwd = self.live_pane_cwd(pane_id);
        self.panes.remove(pane_id);
        self.spawn_pane(pane_id.to_string(), cwd, true, cx);
        self.focus_pane_by_id(pane_id, window, cx);
        cx.notify();
    }

    fn spawn_pane(
        &mut self,
        pane_id: String,
        cwd: Option<PathBuf>,
        restart: bool,
        cx: &mut Context<Self>,
    ) {
        let effective_cwd = cwd.or_else(|| self.resolved_home_cwd());
        let result = TerminalView::mux(
            self.machine.clone(),
            pane_id.clone(),
            effective_cwd.clone(),
            restart,
            cx,
        )
        .map_err(|err| tf("Failed to start a shell: {err}", &[("err", format!("{err:#}"))]));

        let (title, subscriptions) = match &result {
            Ok(term) => {
                let title = term.read(cx).title();
                let id_for_title = pane_id.clone();
                let id_for_meta = pane_id.clone();
                let id_for_exit = pane_id.clone();
                let sub_title = cx.subscribe(
                    term,
                    move |this, _, event: &TerminalTitleChanged, cx| {
                        if let Some(live) = this.panes.get_mut(&id_for_title) {
                            live.title = event.0.clone();
                            if live.agent.is_none() {
                                if let Some(agent) = detect_agent_from_text(&event.0) {
                                    live.agent = Some(agent.to_string());
                                }
                            }
                            cx.notify();
                        }
                    },
                );
                let sub_meta = cx.subscribe(
                    term,
                    move |this, _, event: &TerminalMetaChanged, cx| {
                        let meta: &MuxMeta = &event.0;
                        this.pane_meta.insert(id_for_meta.clone(), meta.clone());
                        let mut changed = this.sync_pane_cwd(&id_for_meta, meta.cwd.as_deref(), cx);
                        if let Some(live) = this.panes.get_mut(&id_for_meta) {
                            if let Some(t) = meta.title.as_deref().filter(|s| !s.is_empty()) {
                                if live.title.as_ref() != t {
                                    live.title = t.to_string().into();
                                    changed = true;
                                }
                            }
                            if meta.agent.is_some() && live.agent != meta.agent {
                                live.agent = meta.agent.clone();
                                changed = true;
                            }
                            if live.status != meta.status {
                                live.status = meta.status.clone();
                                changed = true;
                            }
                            if live.status_kind != meta.status_kind {
                                live.status_kind = meta.status_kind.clone();
                                changed = true;
                            }
                            if live.exited != meta.exited {
                                live.exited = meta.exited;
                                changed = true;
                            }
                        }
                        if changed {
                            cx.notify();
                        }
                    },
                );
                let sub_exit = cx.subscribe(
                    term,
                    move |this, _, _: &TerminalExited, cx| {
                        if let Some(live) = this.panes.get_mut(&id_for_exit) {
                            live.exited = true;
                            cx.notify();
                        }
                    },
                );
                let sub_link = cx.subscribe(
                    term,
                    move |_, _, event: &TerminalOpenUrl, cx| {
                        cx.emit(TerminalWorkspaceEvent::OpenUrl {
                            machine: event.machine.clone(),
                            url: event.url.clone(),
                        });
                    },
                );
                (title, vec![sub_title, sub_meta, sub_exit, sub_link])
            }
            Err(_) => (SharedString::from("Terminal"), Vec::new()),
        };

        let detected = detect_agent_from_text(&title).map(str::to_string);
        let initial_cwd = self
            .pane_meta
            .get(&pane_id)
            .and_then(|m| m.cwd.as_deref())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or(effective_cwd);
        self.panes.insert(
            pane_id,
            LivePane {
                terminal: result,
                title,
                cwd: initial_cwd,
                agent: detected,
                status: None,
                status_kind: None,
                exited: false,
                _subscriptions: subscriptions,
            },
        );
    }

    fn sync_pane_cwd(
        &mut self,
        pane_id: &str,
        raw_cwd: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(raw) = raw_cwd.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let path = PathBuf::from(raw);
        let mut changed = false;
        if let Some(live) = self.panes.get_mut(pane_id) {
            if live.cwd.as_ref() != Some(&path) {
                live.cwd = Some(path.clone());
                changed = true;
            }
        }
        if self.current_workspace_mut().set_pane_cwd(pane_id, path) {
            self.schedule_save(cx);
            changed = true;
        }
        changed
    }

    pub(crate) fn live_pane_cwd(&self, pane_id: &str) -> Option<PathBuf> {
        self.panes
            .get(pane_id)
            .and_then(|live| live.cwd.clone())
            .or_else(|| {
                self.pane_meta
                    .get(pane_id)
                    .and_then(|m| m.cwd.as_deref())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| self.find_pane_cwd(pane_id))
    }

    fn find_pane_cwd(&self, pane_id: &str) -> Option<PathBuf> {
        let ws = self.current_workspace()?;
        for page in &ws.pages {
            for tab in &page.tabs {
                if let Some(cwd) = tab.pane_cwd(pane_id) {
                    return Some(cwd);
                }
            }
        }
        ws.active_page().and_then(|p| p.cwd.clone())
    }

    pub(crate) fn ensure_active_tab_panes_spawned(&mut self, cx: &mut Context<Self>) {
        let specs: Vec<(String, Option<PathBuf>)> = {
            let Some(page) = self.current_workspace().and_then(|ws| ws.active_page()) else {
                return;
            };
            let Some(tab) = page.active_tab() else {
                return;
            };
            let page_cwd = page.cwd.clone();
            let mut out = collect_leaf_specs(&tab.root, &page_cwd);
            for fp in &tab.floating_panes {
                out.push((fp.id.clone(), fp.cwd.clone().or_else(|| page_cwd.clone())));
            }
            out
        };
        for (pane_id, cwd) in specs {
            self.ensure_pane_spawned(&pane_id, cwd, cx);
        }
    }

    fn drop_panes(&mut self, pane_ids: &[String]) {
        for id in pane_ids {
            self.panes.remove(id);
            kill_mux_session_async(self.machine.clone(), id.clone());
        }
    }

    pub(crate) fn raw_pane_title(&self, pane_id: &str) -> Option<&str> {
        self.panes
            .get(pane_id)
            .map(|live| live.title.as_ref())
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                self.pane_meta
                    .get(pane_id)
                    .and_then(|meta| meta.title.as_deref())
                    .filter(|t| !t.trim().is_empty())
            })
    }

    pub(crate) fn live_pane_title(&self, pane_id: &str) -> Option<SharedString> {
        let raw = self.raw_pane_title(pane_id)?;
        let short = super::model::shorten_terminal_title(raw);
        (!short.is_empty()).then(|| SharedString::from(short))
    }

    pub(crate) fn pane_title(&self, pane_id: &str, fallback: &str) -> SharedString {
        self.live_pane_title(pane_id)
            .unwrap_or_else(|| SharedString::from(fallback.to_string()))
    }

    /// Pane header label: shows only the pane's live abbreviated working directory
    /// (since the left glyph already identifies any running agent or plain shell).
    pub(crate) fn pane_header_label(
        &self,
        pane_id: &str,
    ) -> (SharedString, Option<SharedString>) {
        let live_cwd = self
            .panes
            .get(pane_id)
            .and_then(|live| live.cwd.clone())
            .or_else(|| {
                self.pane_meta
                    .get(pane_id)
                    .and_then(|m| m.cwd.as_deref())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            });
        if let Some(cwd) = live_cwd {
            return (
                SharedString::from(super::model::abbreviate_home_path(&cwd)),
                None,
            );
        }
        let raw_title = self.raw_pane_title(pane_id);
        let fallback_cwd = self
            .find_pane_cwd(pane_id)
            .or_else(|| self.resolved_home_cwd());
        let path = super::model::extract_terminal_path(raw_title, fallback_cwd.as_deref())
            .unwrap_or_else(super::model::default_shell_name);
        (SharedString::from(path), None)
    }

    pub(crate) fn tab_display_title(&self, tab: &TerminalTab) -> SharedString {
        if let Some(custom) = tab.title.as_deref().filter(|s| !s.trim().is_empty()) {
            return SharedString::from(custom.to_string());
        }
        let fallback = super::model::default_shell_name();
        self.pane_title(&tab.focused_pane, &fallback)
    }

    // ---- Focus helpers ------------------------------------------------------

    pub fn focus_active_pane(&self, window: &mut Window, cx: &mut Context<Self>) {
        let focused_id = self
            .current_workspace()
            .and_then(|ws| ws.active_page())
            .and_then(|page| page.active_tab())
            .map(|tab| tab.focused_pane.clone());
        if let Some(id) = focused_id {
            self.focus_pane_by_id(&id, window, cx);
        } else {
            self.focus_handle.focus(window, cx);
        }
    }

    pub(crate) fn focus_pane_by_id(&self, pane_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(live) = self.panes.get(pane_id) {
            if let Ok(term) = &live.terminal {
                term.read(cx).focus_handle(cx).focus(window, cx);
                return;
            }
        }
        self.focus_handle.focus(window, cx);
    }

    pub(crate) fn set_focused_pane(
        &mut self,
        pane_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .is_some_and(|tab| {
                let raised = tab.bring_floating_to_front(pane_id);
                if tab.contains_pane(pane_id) && tab.focused_pane != pane_id {
                    tab.focused_pane = pane_id.to_string();
                    true
                } else {
                    raised
                }
            });
        self.focus_pane_by_id(pane_id, window, cx);
        if changed {
            self.schedule_save(cx);
            cx.notify();
        }
    }

    // ---- Two-level Page (Group) & Terminal Tab actions ----------------------

    pub fn toggle_page_collapsed(&mut self, page_id: &str, cx: &mut Context<Self>) {
        if self.current_workspace_mut().toggle_page_collapsed(page_id) {
            self.schedule_save(cx);
            cx.notify();
        }
    }

    /// Activate `tab_id` (used when switching to a Terminal tab in the unified top bar).
    pub fn activate_tab(
        &mut self,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.current_workspace_mut().activate_tab(tab_id) {
            return false;
        }
        self.ensure_active_tab_panes_spawned(cx);
        self.focus_active_pane(window, cx);
        self.schedule_save(cx);
        cx.notify();
        true
    }

    /// Click a Level-2 terminal row in the sidebar: activate it and open/focus
    /// it in the workspace's unified top tab bar.
    pub fn select_tab_by_id(
        &mut self,
        page_id: &str,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = page_id;
        if !self.current_workspace_mut().activate_tab(tab_id) {
            return;
        }
        self.ensure_active_tab_panes_spawned(cx);
        self.focus_active_pane(window, cx);
        self.save_now();
        cx.emit(TerminalWorkspaceEvent::OpenTab(tab_id.to_string()));
        cx.notify();
    }

    pub fn create_page(
        &mut self,
        _parent_unused: Option<&str>,
        cwd: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cwd = cwd.or_else(|| self.resolved_home_cwd());
        let page_id = self.current_workspace_mut().create_page(None, None, cwd);
        let tab_id = self
            .current_workspace()
            .and_then(|ws| ws.find_page(&page_id))
            .and_then(TerminalPage::active_tab)
            .map(|t| t.id.clone());
        self.ensure_active_tab_panes_spawned(cx);
        self.focus_active_pane(window, cx);
        self.sidebar_scroll.scroll_to_bottom();
        cx.on_next_frame(window, |this, _, cx| {
            this.sidebar_scroll.scroll_to_bottom();
            cx.notify();
        });
        self.save_now();
        if let Some(tab_id) = tab_id {
            cx.emit(TerminalWorkspaceEvent::OpenTab(tab_id));
        }
        cx.notify();
    }

    /// Create a new terminal tab inside `page_id`, expanding the group and opening
    /// the new terminal in the workspace's unified top tab bar.
    pub fn new_tab_in_page(
        &mut self,
        page_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let home_cwd = self.resolved_home_cwd();
        let active_cwd = self
            .current_workspace()
            .and_then(|ws| ws.find_page(page_id))
            .and_then(|page| {
                page.cwd.clone().or_else(|| {
                    page.active_tab()
                        .and_then(|tab| self.live_pane_cwd(&tab.focused_pane))
                })
            })
            .or(home_cwd);
        let new_tab_id = {
            let ws = self.current_workspace_mut();
            let page = ws.find_page_mut(page_id)?;
            page.collapsed = false;
            let ix = page.add_tab_with_cwd(active_cwd);
            let tid = page.tabs[ix].id.clone();
            ws.active_page = Some(page_id.to_string());
            tid
        };
        self.ensure_active_tab_panes_spawned(cx);
        self.focus_active_pane(window, cx);
        self.save_now();
        cx.emit(TerminalWorkspaceEvent::OpenTab(new_tab_id.clone()));
        cx.notify();
        Some(new_tab_id)
    }

    /// Create a new terminal tab inside the active page (or a fresh page if none exists),
    /// opening it in the unified top tab bar.
    pub fn create_new_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let home_cwd = self.resolved_home_cwd();
        let existing_page_id = self
            .current_workspace()
            .and_then(|ws| ws.active_page.clone().or_else(|| ws.pages.first().map(|p| p.id.clone())));
        if let Some(page_id) = existing_page_id {
            return self.new_tab_in_page(&page_id, window, cx);
        }
        let page_id = self.current_workspace_mut().create_page(None, None, home_cwd);
        let tab_id = self
            .current_workspace()
            .and_then(|ws| ws.find_page(&page_id))
            .and_then(TerminalPage::active_tab)
            .map(|t| t.id.clone());
        self.ensure_active_tab_panes_spawned(cx);
        self.focus_active_pane(window, cx);
        self.save_now();
        if let Some(ref tid) = tab_id {
            cx.emit(TerminalWorkspaceEvent::OpenTab(tid.clone()));
        }
        cx.notify();
        tab_id
    }

    pub fn duplicate_page(&mut self, page_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(copy_page_id) = self.current_workspace_mut().duplicate_page(page_id) {
            let tab_id = self
                .current_workspace()
                .and_then(|ws| ws.find_page(&copy_page_id))
                .and_then(TerminalPage::active_tab)
                .map(|t| t.id.clone());
            self.ensure_active_tab_panes_spawned(cx);
            self.focus_active_pane(window, cx);
            self.save_now();
            if let Some(tab_id) = tab_id {
                cx.emit(TerminalWorkspaceEvent::OpenTab(tab_id));
            }
            cx.notify();
        }
    }

    pub fn delete_page(&mut self, page_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let removed_tab_ids: Vec<String> = self
            .current_workspace()
            .and_then(|ws| ws.find_page(page_id))
            .map(|p| p.tabs.iter().map(|t| t.id.clone()).collect())
            .unwrap_or_default();
        let removed_panes = self.current_workspace_mut().delete_page(page_id);
        self.drop_panes(&removed_panes);
        if self
            .renaming_node
            .as_ref()
            .is_some_and(|(id, _)| id == page_id)
        {
            self.finish_node_rename(false, cx);
        }
        if self
            .renaming_tab
            .as_ref()
            .is_some_and(|(pid, _, _)| pid == page_id)
        {
            self.finish_tab_rename(false, cx);
        }
        self.save_now();
        if !removed_tab_ids.is_empty() {
            cx.emit(TerminalWorkspaceEvent::TabsRemoved(removed_tab_ids));
        }
        let _ = window;
        cx.notify();
    }

    pub fn duplicate_tab_by_id(
        &mut self,
        page_id: &str,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(copy_id) = self
            .current_workspace_mut()
            .duplicate_tab_by_id(page_id, tab_id)
        {
            self.ensure_active_tab_panes_spawned(cx);
            self.focus_active_pane(window, cx);
            self.save_now();
            cx.emit(TerminalWorkspaceEvent::OpenTab(copy_id));
            cx.notify();
        }
    }

    /// Permanently delete a terminal tab from the sidebar and kill its PTY mux sessions.
    pub fn delete_tab_by_id(
        &mut self,
        page_id: &str,
        tab_id: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(removed_panes) = self.current_workspace_mut().delete_tab(page_id, tab_id) else {
            return;
        };
        self.drop_panes(&removed_panes);
        if self
            .renaming_tab
            .as_ref()
            .is_some_and(|(_, tid, _)| tid == tab_id)
        {
            self.finish_tab_rename(false, cx);
        }
        self.save_now();
        cx.emit(TerminalWorkspaceEvent::TabsRemoved(vec![tab_id.to_string()]));
        cx.notify();
    }

    /// Rename a terminal tab by ID (used by the unified top tab bar inline rename).
    pub fn rename_tab_by_id(&mut self, tab_id: &str, new_title: &str, cx: &mut Context<Self>) {
        let trimmed = new_title.trim();
        if let Some(tab) = self.current_workspace_mut().find_tab_by_id_mut(tab_id) {
            tab.title = (!trimmed.is_empty()).then(|| trimmed.to_string());
            self.save_now();
            cx.notify();
        }
    }

    /// Close the focused pane if the active tab has multiple panes (split or floating).
    /// Returns `true` if a pane was closed, or `false` if only 1 pane remains
    /// (caller should close the top tab while keeping the PTY alive in the background).
    pub fn close_focused_pane_only(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let split_info = self
            .current_workspace()
            .and_then(WorkspaceTerminals::active_page)
            .and_then(TerminalPage::active_tab)
            .map(|tab| {
                (
                    tab.root.leaf_count() + tab.floating_panes.len(),
                    tab.focused_pane.clone(),
                )
            });
        match split_info {
            Some((count, pane_id)) if count > 1 => {
                self.close_pane(&pane_id, window, cx);
                true
            }
            _ => false,
        }
    }

    pub fn pick_page_cwd(&mut self, page_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(crate::i18n::t("Select Folder").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.current_workspace_mut().set_page_cwd(&page_id, Some(path)) {
                    this.save_now();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn clear_page_cwd(&mut self, page_id: &str, cx: &mut Context<Self>) {
        if self.current_workspace_mut().set_page_cwd(page_id, None) {
            self.save_now();
            cx.notify();
        }
    }

    // ---- Inline rename (sidebar page & header tab) --------------------------

    pub(crate) fn start_page_rename(
        &mut self,
        page_id: String,
        current_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx);
            state.set_value(current_name, window, cx);
            state
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        self._node_rename_sub = Some(cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.finish_node_rename(true, cx);
                }
            },
        ));
        self.renaming_node = Some((page_id, input));
        cx.notify();
    }

    pub(crate) fn finish_node_rename(&mut self, keep: bool, cx: &mut Context<Self>) {
        let Some((page_id, input)) = self.renaming_node.take() else {
            return;
        };
        self._node_rename_sub = None;
        if keep {
            let title = input.read(cx).value().to_string();
            if self.current_workspace_mut().rename_page(&page_id, &title) {
                self.save_now();
            }
        }
        cx.notify();
    }

    pub(crate) fn start_tab_rename(
        &mut self,
        page_id: String,
        tab_id: String,
        current_title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx);
            state.set_value(current_title, window, cx);
            state
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        self._tab_rename_sub = Some(cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.finish_tab_rename(true, cx);
                }
            },
        ));
        self.renaming_tab = Some((page_id, tab_id, input));
        cx.notify();
    }

    pub(crate) fn finish_tab_rename(&mut self, keep: bool, cx: &mut Context<Self>) {
        let Some((page_id, tab_id, input)) = self.renaming_tab.take() else {
            return;
        };
        self._tab_rename_sub = None;
        if keep {
            let title = input.read(cx).value().trim().to_string();
            if let Some(page) = self.current_workspace_mut().find_page_mut(&page_id) {
                if let Some(tab) = page.tabs.iter_mut().find(|t| t.id == tab_id) {
                    tab.title = (!title.is_empty()).then_some(title);
                    self.save_now();
                }
            }
        }
        cx.notify();
    }

    // ---- Split pane operations ----------------------------------------------

    pub fn split_focused_pane(
        &mut self,
        axis: SplitAxis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let home_cwd = self.resolved_home_cwd();
        self.current_workspace_mut().ensure_initial_page(home_cwd.clone());
        let target_pane_id = self
            .current_workspace()
            .and_then(WorkspaceTerminals::active_page)
            .and_then(TerminalPage::active_tab)
            .map(|tab| {
                if tab.root.contains_pane(&tab.focused_pane) {
                    tab.focused_pane.clone()
                } else {
                    tab.root.first_leaf_id()
                }
            });
        let preferred_cwd = target_pane_id
            .as_deref()
            .and_then(|id| self.live_pane_cwd(id));
        let spawned = {
            let Some(page) = self.current_workspace_mut().active_page_mut() else {
                return;
            };
            let page_cwd = page.cwd.clone().or(home_cwd);
            let Some(tab) = page.active_tab_mut() else {
                return;
            };
            let new_id = tab.split_focused_in(axis, preferred_cwd, page_cwd.clone());
            new_id.map(|id| {
                let cwd = tab.root.leaf_cwd(&id).or(page_cwd);
                (id, cwd)
            })
        };
        if let Some((pane_id, cwd)) = spawned {
            self.ensure_pane_spawned(&pane_id, cwd, cx);
            self.focus_pane_by_id(&pane_id, window, cx);
            self.save_now();
            cx.notify();
        }
    }

    pub(crate) fn split_specific_pane(
        &mut self,
        pane_id: &str,
        axis: SplitAxis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let home_cwd = self.resolved_home_cwd();
        let preferred_cwd = self.live_pane_cwd(pane_id);
        let spawned = {
            let Some(page) = self.current_workspace_mut().active_page_mut() else {
                return;
            };
            let page_cwd = page.cwd.clone().or(home_cwd);
            let Some(tab) = page.active_tab_mut() else {
                return;
            };
            let new_id = tab.split_pane_in(pane_id, axis, preferred_cwd, page_cwd.clone());
            new_id.map(|id| {
                let cwd = tab.root.leaf_cwd(&id).or(page_cwd);
                (id, cwd)
            })
        };
        if let Some((new_id, cwd)) = spawned {
            self.ensure_pane_spawned(&new_id, cwd, cx);
            self.focus_pane_by_id(&new_id, window, cx);
            self.save_now();
            cx.notify();
        }
    }

    pub(crate) fn close_pane(
        &mut self,
        pane_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let kept_tab = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .map(|tab| tab.close_pane(pane_id));
        match kept_tab {
            Some(true) => {
                self.panes.remove(pane_id);
                kill_mux_session_async(self.machine.clone(), pane_id.to_string());
                self.focus_active_pane(window, cx);
                self.save_now();
                cx.notify();
            }
            Some(false) => {
                // Closing the sole pane of a tab permanently deletes that terminal tab.
                let target = self
                    .current_workspace()
                    .and_then(WorkspaceTerminals::active_page)
                    .and_then(|page| {
                        page.active_tab()
                            .map(|tab| (page.id.clone(), tab.id.clone()))
                    });
                if let Some((page_id, tab_id)) = target {
                    self.delete_tab_by_id(&page_id, &tab_id, window, cx);
                }
            }
            None => {}
        }
    }

    pub fn toggle_zoom_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .is_some_and(TerminalTab::toggle_zoom);
        if changed {
            self.focus_active_pane(window, cx);
            self.schedule_save(cx);
            cx.notify();
        }
    }

    pub(crate) fn toggle_zoom_specific_pane(
        &mut self,
        pane_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .is_some_and(|tab| {
                if !tab.root.contains_pane(pane_id) {
                    return false;
                }
                tab.focused_pane = pane_id.to_string();
                tab.toggle_zoom()
            });
        if changed {
            self.focus_active_pane(window, cx);
            self.schedule_save(cx);
            cx.notify();
        }
    }

    pub fn equalize_panes(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
        {
            tab.root.equalize();
            self.save_now();
            cx.notify();
        }
    }

    pub fn focus_pane_in_direction(
        &mut self,
        dir: FocusDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = self
            .current_workspace()
            .and_then(WorkspaceTerminals::active_page)
            .and_then(TerminalPage::active_tab)
            .filter(|tab| tab.zoomed_pane.is_none())
            .and_then(|tab| tab.root.neighbor_in_direction(&tab.focused_pane, dir));
        if let Some(pane_id) = next {
            self.set_focused_pane(&pane_id, window, cx);
        }
    }

    pub fn cycle_pane(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let next = self
            .current_workspace()
            .and_then(WorkspaceTerminals::active_page)
            .and_then(TerminalPage::active_tab)
            .and_then(|tab| tab.root.cycle_pane(&tab.focused_pane, delta));
        if let Some(pane_id) = next {
            // Unzoom if cycling away from the zoomed pane.
            if let Some(tab) = self
                .current_workspace_mut()
                .active_page_mut()
                .and_then(TerminalPage::active_tab_mut)
            {
                if tab.zoomed_pane.is_some() {
                    tab.zoomed_pane = Some(pane_id.clone());
                }
            }
            self.set_focused_pane(&pane_id, window, cx);
        }
    }

    pub(crate) fn resize_split_at(
        &mut self,
        split_id: &str,
        axis: SplitAxis,
        pointer: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(bounds) = self.split_bounds.borrow().get(split_id).copied() else {
            return;
        };
        let ratio = match axis {
            SplitAxis::Horizontal => {
                if bounds.size.width <= px(1.) {
                    return;
                }
                (pointer.x - bounds.origin.x) / bounds.size.width
            }
            SplitAxis::Vertical => {
                if bounds.size.height <= px(1.) {
                    return;
                }
                (pointer.y - bounds.origin.y) / bounds.size.height
            }
        };
        let changed = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .is_some_and(|tab| tab.root.set_split_ratio(split_id, ratio));
        if changed {
            self.schedule_save(cx);
            cx.notify();
        }
    }

    pub(crate) fn reset_split_ratio(&mut self, split_id: &str, cx: &mut Context<Self>) {
        let changed = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .is_some_and(|tab| tab.root.set_split_ratio(split_id, 0.5));
        if changed {
            self.save_now();
            cx.notify();
        }
    }

    // ---- Native Drag-and-Drop & Floating Pane operations --------------------

    pub(crate) fn reorder_page_at(
        &mut self,
        page_id: &str,
        pointer: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.dragging_page = Some(page_id.to_string());
        let page_ids: Vec<String> = self
            .current_workspace()
            .map(|ws| ws.pages.iter().map(|p| p.id.clone()).collect())
            .unwrap_or_default();
        let Some(current_ix) = page_ids.iter().position(|id| id == page_id) else {
            return;
        };
        let bounds_map = self.page_bounds.borrow();
        let mut target_ix = current_ix;
        for (ix, id) in page_ids.iter().enumerate() {
            if ix == current_ix {
                continue;
            }
            let Some(bounds) = bounds_map.get(id) else {
                continue;
            };
            let mid = bounds.center().y;
            if ix > current_ix && pointer.y > mid + px(2.) {
                target_ix = ix;
            } else if ix < current_ix && pointer.y < mid - px(2.) {
                target_ix = ix;
                break;
            }
        }
        drop(bounds_map);

        if target_ix != current_ix && self.current_workspace_mut().move_page(page_id, target_ix) {
            self.schedule_save(cx);
            cx.notify();
        }
    }

    pub(crate) fn reorder_tab_vertical_at(
        &mut self,
        page_id: &str,
        tab_id: &str,
        pointer: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.dragging_tab = Some(tab_id.to_string());
        let tab_ids: Vec<String> = self
            .current_workspace()
            .and_then(|ws| ws.find_page(page_id))
            .map(|page| page.tabs.iter().map(|t| t.id.clone()).collect())
            .unwrap_or_default();
        let Some(current_ix) = tab_ids.iter().position(|id| id == tab_id) else {
            return;
        };
        let bounds_map = self.tab_bounds.borrow();
        let mut target_ix = current_ix;
        for (ix, id) in tab_ids.iter().enumerate() {
            if ix == current_ix {
                continue;
            }
            let Some(bounds) = bounds_map.get(id) else {
                continue;
            };
            let mid = bounds.center().y;
            if ix > current_ix && pointer.y > mid + px(2.) {
                target_ix = ix;
            } else if ix < current_ix && pointer.y < mid - px(2.) {
                target_ix = ix;
                break;
            }
        }
        drop(bounds_map);

        if target_ix != current_ix {
            let moved = self
                .current_workspace_mut()
                .find_page_mut(page_id)
                .is_some_and(|page| page.move_tab(current_ix, target_ix));
            if moved {
                self.schedule_save(cx);
                cx.notify();
            }
        }
    }

    pub(crate) fn move_tab_to_page(
        &mut self,
        source_page_id: &str,
        tab_id: &str,
        target_page_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dragging_tab = None;
        if self
            .current_workspace_mut()
            .move_tab_to_page(source_page_id, tab_id, target_page_id)
        {
            self.ensure_active_tab_panes_spawned(cx);
            self.focus_active_pane(window, cx);
            self.save_now();
            cx.emit(TerminalWorkspaceEvent::OpenTab(tab_id.to_string()));
            cx.notify();
        }
    }

    pub(crate) fn update_pane_drop_target(
        &mut self,
        source_pane_id: &str,
        pointer: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        if self.dragging_pane.as_deref() != Some(source_pane_id) {
            self.dragging_pane = Some(source_pane_id.to_string());
            changed = true;
        }
        let next_target = {
            let docked_ids: Vec<String> = self
                .current_workspace()
                .and_then(WorkspaceTerminals::active_page)
                .and_then(TerminalPage::active_tab)
                .map(|tab| tab.root.leaf_ids())
                .unwrap_or_default();
            let bounds_map = self.pane_bounds.borrow();
            let mut found = None;
            for id in docked_ids {
                if id == source_pane_id {
                    continue;
                }
                let Some(bounds) = bounds_map.get(&id).copied() else {
                    continue;
                };
                if bounds.contains(&pointer) && bounds.size.width > px(1.) && bounds.size.height > px(1.) {
                    let rx = ((pointer.x - bounds.origin.x) / bounds.size.width).clamp(0.0, 1.0);
                    let ry = ((pointer.y - bounds.origin.y) / bounds.size.height).clamp(0.0, 1.0);
                    let zone = compute_pane_drop_zone(rx, ry);
                    found = Some((id, zone));
                    break;
                }
            }
            found
        };
        if self.pane_drop_target != next_target {
            self.pane_drop_target = next_target;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    pub(crate) fn commit_pane_drop(
        &mut self,
        drag: &DraggedPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dragging_pane = None;
        let Some((target_id, zone)) = self.pane_drop_target.take() else {
            cx.notify();
            return;
        };
        let moved = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .is_some_and(|tab| tab.move_pane(&drag.pane_id, &target_id, zone));
        if moved {
            self.focus_pane_by_id(&drag.pane_id, window, cx);
            self.save_now();
        }
        cx.notify();
    }

    pub(crate) fn move_pane_to_tab(
        &mut self,
        drag: &DraggedPane,
        target_page_id: &str,
        target_tab_id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dragging_pane = None;
        self.pane_drop_target = None;
        let src_tab_id = drag.tab_id.clone();
        if self.current_workspace_mut().move_pane_to_tab(
            &drag.page_id,
            &drag.tab_id,
            &drag.pane_id,
            target_page_id,
            target_tab_id,
        ) {
            let src_still_exists = self.has_tab(&src_tab_id);
            let opened_tab_id = self
                .current_workspace()
                .and_then(WorkspaceTerminals::active_tab_id);
            self.ensure_active_tab_panes_spawned(cx);
            self.focus_pane_by_id(&drag.pane_id, window, cx);
            self.save_now();
            if !src_still_exists {
                cx.emit(TerminalWorkspaceEvent::TabsRemoved(vec![src_tab_id]));
            }
            if let Some(tid) = opened_tab_id {
                cx.emit(TerminalWorkspaceEvent::OpenTab(tid));
            }
            cx.notify();
        }
    }

    pub fn move_pane_to_tab_by_id(
        &mut self,
        drag: &DraggedPane,
        target_tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((page, _, _)) = self.current_workspace().and_then(|ws| ws.find_tab(target_tab_id)) else {
            return;
        };
        let target_page_id = page.id.clone();
        self.move_pane_to_tab(drag, &target_page_id, Some(target_tab_id), window, cx);
    }

    pub fn move_pane_to_new_tab(
        &mut self,
        drag: &DraggedPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_page_id = drag.page_id.clone();
        self.move_pane_to_tab(drag, &target_page_id, None, window, cx);
    }

    pub(crate) fn float_pane(
        &mut self,
        pane_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let floated = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .is_some_and(|tab| tab.float_pane(pane_id));
        if floated {
            self.focus_pane_by_id(pane_id, window, cx);
            self.save_now();
            cx.notify();
        }
    }

    pub(crate) fn dock_floating_pane(
        &mut self,
        pane_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let docked = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .is_some_and(|tab| tab.dock_floating_pane(pane_id));
        if docked {
            self.focus_pane_by_id(pane_id, window, cx);
            self.save_now();
            cx.notify();
        }
    }

    pub(crate) fn set_floating_minimized(
        &mut self,
        pane_id: &str,
        minimized: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .is_some_and(|tab| tab.set_floating_minimized(pane_id, minimized));
        if changed {
            self.focus_active_pane(window, cx);
            self.save_now();
            cx.notify();
        }
    }

    pub(crate) fn move_floating_pane_at(
        &mut self,
        pane_id: &str,
        grab_offset: Point<Pixels>,
        pointer: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(canvas) = *self.canvas_bounds.borrow() else {
            return;
        };
        if canvas.size.width <= px(1.) || canvas.size.height <= px(1.) {
            return;
        }
        let changed = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .and_then(|tab| tab.floating_panes.iter_mut().find(|fp| fp.id == pane_id))
            .is_some_and(|fp| {
                let next_x = (pointer.x - grab_offset.x - canvas.origin.x) / canvas.size.width;
                let next_y = (pointer.y - grab_offset.y - canvas.origin.y) / canvas.size.height;
                let prev = (fp.x, fp.y);
                fp.x = next_x;
                fp.y = next_y;
                fp.clamp_geometry();
                (fp.x - prev.0).abs() > 1e-4 || (fp.y - prev.1).abs() > 1e-4
            });
        if changed {
            self.schedule_save(cx);
            cx.notify();
        }
    }

    pub(crate) fn resize_floating_pane_at(
        &mut self,
        pane_id: &str,
        edge: FloatingResizeEdge,
        pointer: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(canvas) = *self.canvas_bounds.borrow() else {
            return;
        };
        if canvas.size.width <= px(1.) || canvas.size.height <= px(1.) {
            return;
        }
        let rx = ((pointer.x - canvas.origin.x) / canvas.size.width).clamp(0.0, 1.0);
        let ry = ((pointer.y - canvas.origin.y) / canvas.size.height).clamp(0.0, 1.0);
        let changed = self
            .current_workspace_mut()
            .active_page_mut()
            .and_then(TerminalPage::active_tab_mut)
            .and_then(|tab| tab.floating_panes.iter_mut().find(|fp| fp.id == pane_id))
            .is_some_and(|fp| {
                let prev = (fp.x, fp.y, fp.width, fp.height);
                match edge {
                    FloatingResizeEdge::Right => {
                        fp.width = (rx - fp.x).clamp(FloatingPane::MIN_WIDTH, 1.0 - fp.x);
                    }
                    FloatingResizeEdge::Bottom => {
                        fp.height = (ry - fp.y).clamp(FloatingPane::MIN_HEIGHT, 1.0 - fp.y);
                    }
                    FloatingResizeEdge::BottomRight => {
                        fp.width = (rx - fp.x).clamp(FloatingPane::MIN_WIDTH, 1.0 - fp.x);
                        fp.height = (ry - fp.y).clamp(FloatingPane::MIN_HEIGHT, 1.0 - fp.y);
                    }
                    FloatingResizeEdge::Left => {
                        let right = fp.x + fp.width;
                        let new_x = rx.clamp(0.0, (right - FloatingPane::MIN_WIDTH).max(0.0));
                        fp.x = new_x;
                        fp.width = right - new_x;
                    }
                    FloatingResizeEdge::BottomLeft => {
                        let right = fp.x + fp.width;
                        let new_x = rx.clamp(0.0, (right - FloatingPane::MIN_WIDTH).max(0.0));
                        fp.x = new_x;
                        fp.width = right - new_x;
                        fp.height = (ry - fp.y).clamp(FloatingPane::MIN_HEIGHT, 1.0 - fp.y);
                    }
                }
                fp.clamp_geometry();
                (fp.x - prev.0).abs() > 1e-4
                    || (fp.y - prev.1).abs() > 1e-4
                    || (fp.width - prev.2).abs() > 1e-4
                    || (fp.height - prev.3).abs() > 1e-4
            });
        if changed {
            self.schedule_save(cx);
            cx.notify();
        }
    }
}

fn compute_pane_drop_zone(rx: f32, ry: f32) -> PaneDropZone {
    const EDGE: f32 = 0.28;
    let d_left = rx;
    let d_right = 1.0 - rx;
    let d_top = ry;
    let d_bottom = 1.0 - ry;
    let min_edge = d_left.min(d_right).min(d_top).min(d_bottom);
    if min_edge >= EDGE {
        return PaneDropZone::Center;
    }
    if min_edge == d_left {
        PaneDropZone::Left
    } else if min_edge == d_right {
        PaneDropZone::Right
    } else if min_edge == d_top {
        PaneDropZone::Top
    } else {
        PaneDropZone::Bottom
    }
}

fn mux_meta_visibly_equal(a: &MuxMeta, b: &MuxMeta) -> bool {
    a.id == b.id
        && a.cwd == b.cwd
        && a.title == b.title
        && a.agent == b.agent
        && a.status == b.status
        && a.status_kind == b.status_kind
        && a.exited == b.exited
}

fn collect_leaf_specs(node: &PaneNode, fallback_cwd: &Option<PathBuf>) -> Vec<(String, Option<PathBuf>)> {
    let mut out = Vec::new();
    collect_leaf_specs_rec(node, fallback_cwd, &mut out);
    out
}

fn collect_leaf_specs_rec(
    node: &PaneNode,
    fallback_cwd: &Option<PathBuf>,
    out: &mut Vec<(String, Option<PathBuf>)>,
) {
    match node {
        PaneNode::Leaf { id, cwd, .. } => {
            out.push((id.clone(), cwd.clone().or_else(|| fallback_cwd.clone())));
        }
        PaneNode::Split { first, second, .. } => {
            collect_leaf_specs_rec(first, fallback_cwd, out);
            collect_leaf_specs_rec(second, fallback_cwd, out);
        }
    }
}
}

pub use ui::{
    CloseTerminalTab, EqualizePanes, FocusDirection, FocusNextPane, FocusPaneDown, FocusPaneLeft,
    FocusPaneRight, FocusPaneUp, FocusPrevPane, NewTerminalPage, SplitAxis, SplitPaneDown,
    SplitPaneRight, TerminalWorkspace, TerminalWorkspaceEvent, ToggleZoomPane,
};
pub(crate) use ui::{
    DraggedPage, DraggedPane, DraggedTab, FloatingPaneDrag, FloatingPaneResize,
    FloatingResizeEdge, SplitDividerDrag,
};
