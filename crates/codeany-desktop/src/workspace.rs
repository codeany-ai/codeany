//! The main window: sidebar, conversation or editor, and the surfaces panel.

use crate::style::AppButtonStyle as _;

use std::{
    cell::Cell,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, kbd::Kbd,
    popover::Popover,
    button::{Button, ButtonCustomVariant, ButtonVariants as _},
    input::{Editor, EditorState, Input, InputEvent, InputState},
    menu::ContextMenuExt as _,
    notification::{Notification, NotificationType},
    resizable::{HandleEdge, resize_handle},
    window_paddings,
    WindowExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use gpui_kit::assets::IconName;

use crate::{
    CloseTab, NewTab, NewThread, NextTab, OpenFolder, PrevTab, ReopenTab, SelectLastTab,
    SelectTab1, SelectTab2, SelectTab3, SelectTab4, SelectTab5, SelectTab6, SelectTab7, SelectTab8, OpenSettings, OpenUsage, OpenSurface, RefreshProject, Save, Search,
    OpenEditor, ToggleGitPanel, ToggleSidebar, ToggleTerminal, ToggleThreadMap,
    agent_panel::{AgentPanel, AgentPanelEvent, ChatTabIcon, GroupOverview, SidebarTab},
    search_palette::{self, SearchPalette, SearchPaletteEvent, Target},
    file_tree::{FileTree, FileTreeEvent},
    git::{self, RepoSnapshot},
    surface_host::{SurfaceHost, SurfaceHostEvent},
    terminal_workspace::{
        CloseTerminalTab, DraggedPane, EqualizePanes, FocusDirection, FocusNextPane, FocusPaneDown,
        FocusPaneLeft, FocusPaneRight, FocusPaneUp, FocusPrevPane, NewTerminalPage, SplitAxis,
        SplitPaneDown, SplitPaneRight, TerminalWorkspace, TerminalWorkspaceEvent, ToggleZoomPane,
    },
    threads::SidebarLayout,
};
use crate::style::chrome_button;
use crate::style::layout;
use crate::style::size::{TEXT, ICON, TAB_ACTION_ICON};
use crate::i18n::{t, tf};

const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const POLL_INTERVAL: Duration = Duration::from_secs(3);
const SIDEBAR_DEFAULT: Pixels = px(260.);
const SIDEBAR_MIN: Pixels = px(220.);
const SIDEBAR_MAX: Pixels = px(600.);
const LEFT_RAIL_WIDTH: Pixels = px(48.);
const CONVERSATION_MIN: Pixels = px(420.);
const SURFACES_DEFAULT: Pixels = px(360.);
const SURFACES_MIN: Pixels = px(300.);
const SURFACES_MAX: Pixels = px(720.);

pub fn minimum_window_size() -> Size<Pixels> {
    size(SIDEBAR_MIN + CONVERSATION_MIN + SURFACES_MIN, px(0.))
}

/// Open a main window on folder `root` and workspace `workspace` (each
/// picked by the window when `None`), offset from the window in front.
pub fn open_main_window(root: Option<PathBuf>, workspace: Option<String>, cx: &mut App) {
    let mut bounds = WindowBounds::centered(size(px(1280.), px(820.)), cx);
    if let Some(front) = cx.active_window().and_then(|w| w.update(cx, |_, window, _| window.bounds()).ok()) {
        let mut moved = front;
        moved.origin = moved.origin + point(px(28.), px(28.));
        bounds = WindowBounds::Windowed(moved);
    }
    let options = WindowOptions {
        window_bounds: Some(bounds),
        window_min_size: Some(minimum_window_size()),
        titlebar: Some(TitlebarOptions {
            title: Some("CodeAny".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(14.), px(13.))),
        }),
        window_decorations: window_decorations(),
        ..Default::default()
    };
    if let Err(err) = gpui_kit::open_window(options, cx, move |window, cx| {
        crate::style::apply(window, cx);
        cx.new(|cx| Workspace::new(root, workspace, window, cx))
    }) {
        eprintln!("codeany: cannot open a window: {err:#}");
    }
}

/// ⌘⇧N: a window on a workspace no window shows yet; with none left, the
/// window showing the one used last comes to the front.
pub fn open_new_window(cx: &mut App) {
    let hub = crate::hub::hub(cx);
    let shared = hub.read(cx).shared();
    crate::hub_view::prune(&mut shared.borrow_mut(), cx);
    let free = shared.borrow().free_workspace();
    match free {
        Some(id) => open_main_window(None, Some(id), cx),
        None => {
            let last = {
                let s = shared.borrow();
                s.store.active_workspace.as_deref().and_then(|id| s.view_of(id, u64::MAX))
            };
            if let Some(view) = last {
                crate::hub_view::WindowRef::of(&view).window.update(cx, |_, window, _| window.activate_window()).ok();
            }
        }
    }
}

enum TabContent {
    Editor(Entity<EditorState>),
    Message(SharedString),
}

struct EditorTab {
    /// The device the file is on; `None` is this one.
    machine: Option<String>,
    path: PathBuf,
    content: TabContent,
    dirty: bool,
    modified_at: Option<SystemTime>,
    _subscription: Option<Subscription>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Agent,
    Editor,
}

#[derive(Clone, Copy)]
enum PanelDivider {
    Sidebar,
    Surfaces,
}

impl Render for PanelDivider {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// Room for the macOS traffic lights in the transparent title bar; on Linux
/// the window buttons drawn by [`Workspace::render_window_buttons`] sit there.
pub(crate) const TRAFFIC_LIGHTS_WIDTH: f32 = 86.;
/// How far a press in the title bar travels before it drags the window, so
/// a click on one of its buttons stays a click.
const WINDOW_DRAG_SLOP: Pixels = px(4.);

/// Linux draws no title bar for a window like this one, so the window draws
/// its own frame: the shadow and resize edges come with the root, the
/// buttons and the dragging from [`Workspace`].
fn window_decorations() -> Option<WindowDecorations> {
    cfg!(target_os = "linux").then_some(WindowDecorations::Client)
}

/// Whether this window draws its own title bar buttons: on Linux when it
/// draws its own frame, on Windows unless full screen, where the system
/// answers for no part of the window.
fn draws_window_buttons(window: &Window) -> bool {
    if cfg!(target_os = "windows") {
        return !window.is_fullscreen();
    }
    cfg!(target_os = "linux") && matches!(window.window_decorations(), Decorations::Client { .. })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RenamingTab {
    Thread(u64),
    Terminal(String),
}

pub struct Workspace {
    root: Option<PathBuf>,
    /// The unified top tab whose title is being typed: thread or terminal, plus the input.
    renaming_tab: Option<(RenamingTab, Entity<InputState>)>,
    _rename_subscription: Option<Subscription>,
    /// The active thread's worktree, shown in the file tree, surfaces and git
    /// status in place of `root`.
    work_dir: Option<PathBuf>,
    /// The other device the conversation shown runs on, and its folder
    /// there: the surfaces show that in place of anything on this one.
    remote: Option<(String, Option<PathBuf>)>,
    /// The active bot id when showing a bot private chat.
    active_bot: Option<String>,
    active_bot_chat: bool,
    /// The active plain chat thread id on another device.
    active_remote_chat_thread: Option<u64>,
    /// The currently open conversation thread id (any local/remote/bot thread).
    active_thread_id: Option<u64>,
    /// The main window shows the agent; an editor window, opened from it, the editor.
    mode: Mode,
    /// From the main window: its editor window, while open.
    editor_window: Option<(AnyWindowHandle, WeakEntity<Workspace>)>,
    /// From an editor window: the main window that opened it.
    main_window: Option<(AnyWindowHandle, WeakEntity<Workspace>)>,
    agent_panel: Entity<AgentPanel>,
    /// The panel's conversation and thread list, embedded cached.
    chat_view: Entity<crate::panel_views::ChatView>,
    sidebar_view: Entity<crate::panel_views::SidebarView>,
    settings: Entity<crate::settings::Settings>,
    usage_panel: Entity<crate::usage_panel::UsagePanel>,
    file_tree: Entity<FileTree>,
    surfaces: Entity<SurfaceHost>,
    terminal_workspace: Entity<TerminalWorkspace>,
    tabs: Vec<EditorTab>,
    active_tab: Option<usize>,
    chat_tabs_scroll: ScrollHandle,
    last_chat_tab: Cell<Option<(usize, usize)>>,
    git: RepoSnapshot,
    overview_open: bool,
    overview_model_picker: bool,
    overview_access_picker: bool,
    overview_git: Option<((Option<String>, PathBuf), Option<RepoSnapshot>)>,
    overview_poll: Option<Task<()>>,
    /// Active chat-tab context menu token used to temporarily hide native webviews.
    chat_tab_menu_id: usize,
    chat_tab_menu_open: bool,
    show_sidebar: bool,
    sidebar_width: Pixels,
    surfaces_width: Pixels,
    focus_handle: FocusHandle,
    /// Where a press in the title bar landed, until it drags the window or lets go.
    window_drag: Option<Point<Pixels>>,
    /// The open search palette's subscription.
    _palette: Option<Subscription>,
    _poll_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

pub(crate) fn language_for(path: &Path) -> &'static str {
    let name = crate::paths::remote_file_name(path)
        .map(|n| n.to_lowercase())
        .unwrap_or_default();
    match name.as_str() {
        "cargo.lock" => return "toml",
        "makefile" | "gnumakefile" => return "make",
        ".bashrc" | ".zshrc" | ".profile" | ".bash_profile" => return "bash",
        _ => {}
    }
    let ext = crate::paths::remote_extension(path)
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "rs" => "rust",
        "go" => "go",
        "py" | "pyi" => "python",
        "js" | "mjs" | "cjs" | "jsx" => "javascript",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "json" | "jsonc" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" | "markdown" | "mdx" => "markdown",
        "sh" | "bash" | "zsh" => "bash",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "cpp",
        "css" | "scss" => "css",
        "html" | "htm" | "svg" | "xml" => "html",
        "java" => "java",
        "diff" | "patch" => "diff",
        _ => "text",
    }
}

fn modified_at(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Read a file for display, or explain why it cannot be shown.
fn load_text(path: &Path) -> Result<String, SharedString> {
    let meta = std::fs::metadata(path).map_err(|e| SharedString::from(e.to_string()))?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(too_large(meta.len()));
    }
    let bytes = std::fs::read(path).map_err(|e| SharedString::from(e.to_string()))?;
    text_of(bytes)
}

fn too_large(bytes: u64) -> SharedString {
    tf("File is too large to open ({size} MB)", &[("size", (bytes / 1024 / 1024).to_string())]).into()
}

fn text_of(bytes: Vec<u8>) -> Result<String, SharedString> {
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return Err(t("Binary file is not displayed").into());
    }
    String::from_utf8(bytes).map_err(|_| t("File is not valid UTF-8").into())
}

/// [`load_text`] for a file on another device, through its agl. Blocks.
fn load_remote_text(machine: &str, path: &Path) -> Result<String, SharedString> {
    use base64::Engine as _;
    // Its size first: a big file is not worth the trip. Prefer cross-platform
    // `fs.stat`, falling back to `wc -c` on older POSIX remotes.
    let size = if let Ok(stat) = crate::exec::call_sync(machine, "fs.stat", serde_json::json!({ "path": path })) {
        if stat["exists"].as_bool() == Some(false) {
            return Err(format!("{} does not exist", path.display()).into());
        }
        stat["size"].as_u64()
    } else {
        let dir = crate::paths::remote_parent(path).unwrap_or_else(|| PathBuf::from("/"));
        let name = path.to_string_lossy();
        crate::exec::run(Some(machine), &dir, &["wc", "-c", &name], &[])
            .ok()
            .filter(|out| out.ok())
            .and_then(|out| out.stdout.split_whitespace().next()?.parse().ok())
    };
    if let Some(size) = size
        && size > MAX_FILE_BYTES
    {
        return Err(too_large(size));
    }
    let file = crate::exec::call(machine, "fs.read", serde_json::json!({ "path": path })).map_err(SharedString::from)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(file["content_base64"].as_str().unwrap_or_default())
        .map_err(|err| SharedString::from(err.to_string()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large(bytes.len() as u64));
    }
    text_of(bytes)
}

/// Write a file on another device, through its agl. Blocks.
fn save_remote_text(machine: &str, path: &Path, text: &str) -> Result<(), String> {
    use base64::Engine as _;
    let content = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    crate::exec::call(machine, "fs.write", serde_json::json!({ "path": path, "content_base64": content })).map(|_| ())
}

impl Workspace {
    /// The main window, showing the agent.
    pub fn new(root: Option<PathBuf>, workspace: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let agent_panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
        // Launched without a folder (from Finder or the Dock): pick up where
        // the last run left off, in the workspace shown. The very first run
        // opens nothing.
        let root = root.or_else(|| agent_panel.read(cx).default_root());
        let this = Self::build(root, Mode::Agent, agent_panel, None, window, cx);
        if let Some(tab_id) = this.active_terminal_tab(cx) {
            this.terminal_workspace.update(cx, |tw, cx| {
                tw.activate_tab(&tab_id, window, cx);
            });
        } else {
            let handle = this.agent_panel.read(cx).composer_focus_handle(cx);
            handle.focus(window, cx);
        }
        this
    }

    /// An editor window for `root`. It shares the main window's agent panel
    /// (for settings and the search palette) without showing or steering it.
    fn new_editor(
        machine: Option<String>,
        root: Option<PathBuf>,
        main_window: (AnyWindowHandle, WeakEntity<Workspace>),
        agent_panel: Entity<AgentPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(None, Mode::Editor, agent_panel, Some(main_window), window, cx);
        if root.is_some() {
            this.set_location(machine, root, window, cx);
        }
        this.focus_handle.focus(window, cx);
        this
    }

    fn build(
        root: Option<PathBuf>,
        mode: Mode,
        agent_panel: Entity<AgentPanel>,
        main_window: Option<(AnyWindowHandle, WeakEntity<Workspace>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let file_tree = cx.new(FileTree::new);
        let surfaces = cx.new(|cx| SurfaceHost::new(mode == Mode::Agent, cx));
        let (ws_id, ws_machine) = {
            let panel = agent_panel.read(cx);
            (panel.active_workspace_id(), panel.workspace_machine())
        };
        let terminal_workspace = cx.new(|cx| TerminalWorkspace::new(ws_id, ws_machine, root.clone(), cx));

        let mut subscriptions = vec![
            cx.subscribe_in(
                &file_tree,
                window,
                |this, _, event: &FileTreeEvent, window, cx| match event {
                    FileTreeEvent::OpenFile(path) => {
                        let machine = this.remote.as_ref().map(|(machine, _)| machine.clone());
                        this.open_file(machine, path.clone(), window, cx);
                    }
                },
            ),
            cx.subscribe_in(&surfaces, window, |this, _, event: &SurfaceHostEvent, window, cx| match event {
                SurfaceHostEvent::OpenFile { machine, path } => {
                    this.preview_or_open_file(machine.clone(), path.clone(), window, cx);
                }
                SurfaceHostEvent::OpenInEditor { machine, path } => {
                    this.show_file(machine.clone(), path.clone(), window, cx);
                }
                SurfaceHostEvent::ToggleSidebar => this.toggle_sidebar(&ToggleSidebar, window, cx),
                SurfaceHostEvent::Navigate(forward) => {
                    let forward = *forward;
                    this.agent_panel.update(cx, |panel, cx| panel.navigate(forward, window, cx));
                    this.sync_chrome(cx);
                }
                SurfaceHostEvent::SubmitToThread { thread_id, text } => {
                    let thread_id = *thread_id;
                    let text = text.clone();
                    this.agent_panel
                        .update(cx, |panel, cx| panel.submit_from_surface(thread_id, text, cx));
                }
                SurfaceHostEvent::JumpToTurn { thread_id, turn_ix } => {
                    let thread_id = *thread_id;
                    let turn_ix = *turn_ix;
                    this.agent_panel
                        .update(cx, |panel, cx| panel.scroll_to_turn(thread_id, turn_ix, window, cx));
                }
            }),
            cx.observe(&surfaces, |_, _, cx| cx.notify()),
            cx.subscribe_in(&terminal_workspace, window, |this, _, event: &TerminalWorkspaceEvent, window, cx| match event {
                TerminalWorkspaceEvent::OpenTab(tab_id) => {
                    let tab_id = tab_id.clone();
                    this.agent_panel.update(cx, |panel, cx| panel.open_terminal_tab(tab_id, cx));
                    this.sync_surfaces(window, cx);
                    cx.notify();
                }
                TerminalWorkspaceEvent::TabsRemoved(removed_ids) => {
                    let removed_ids = removed_ids.clone();
                    this.agent_panel.update(cx, |panel, cx| {
                        panel.remove_terminal_tabs(&removed_ids, window, cx);
                    });
                    this.sync_surfaces(window, cx);
                    cx.notify();
                }
                TerminalWorkspaceEvent::OpenUrl { machine, url } => {
                    if this.overview_open {
                        this.set_overview_open(false, cx);
                    }
                    this.surfaces.update(cx, |surfaces, cx| {
                        surfaces.open_url_on(machine.clone(), url.clone(), window, cx);
                    });
                }
            }),
            cx.observe_in(&terminal_workspace, window, |this, _, window, cx| {
                if this.is_terminal_mode(cx) {
                    this.sync_surfaces(window, cx);
                }
                cx.notify();
            }),
            // The system went light or dark: each window redraws in its theme.
            cx.observe_window_appearance(window, |_, _, cx| crate::style::changed(cx)),
        ];
        if mode == Mode::Agent {
            subscriptions.push(
                cx.observe_global::<crate::updater::AvailableUpdate>(|_, cx| cx.notify()),
            );
            subscriptions.push(
                cx.observe_global::<crate::desktop_core::ServiceUpgradeStatus>(|_, cx| cx.notify()),
            );
            subscriptions.push(cx.subscribe_in(&agent_panel, window, Self::on_agent_event));
            subscriptions.push(cx.observe_in(&agent_panel, window, |this, _, window, cx| {
                this.sync_agent_surface_location(window, cx);
                this.sync_terminal_workspace_context(cx);
                this.sync_chrome(cx);
                this.sync_surface_overlay(window, cx);
                cx.notify();
            }));
        }

        let mut this = Self {
            root: None,
            work_dir: None,
            remote: None,
            active_bot: None,
            active_bot_chat: false,
            active_remote_chat_thread: None,
            active_thread_id: None,
            renaming_tab: None,
            _rename_subscription: None,
            mode,
            editor_window: None,
            main_window,
            settings: cx.new(|cx| crate::settings::Settings::new(&agent_panel, cx)),
            usage_panel: cx.new(|cx| crate::usage_panel::UsagePanel::new(&agent_panel, cx)),
            chat_view: cx.new(|cx| crate::panel_views::ChatView::new(agent_panel.clone(), cx)),
            sidebar_view: cx.new(|cx| crate::panel_views::SidebarView::new(agent_panel.clone(), terminal_workspace.clone(), cx)),
            agent_panel,
            file_tree,
            surfaces,
            terminal_workspace,
            tabs: Vec::new(),
            active_tab: None,
            chat_tabs_scroll: ScrollHandle::new(),
            last_chat_tab: Cell::new(None),
            git: RepoSnapshot::default(),
            overview_open: false,
            overview_model_picker: false,
            overview_access_picker: false,
            overview_git: None,
            overview_poll: None,
            chat_tab_menu_id: 0,
            chat_tab_menu_open: false,
            show_sidebar: true,
            sidebar_width: SIDEBAR_DEFAULT,
            surfaces_width: SURFACES_DEFAULT,
            focus_handle: cx.focus_handle(),
            window_drag: None,
            _palette: None,
            _poll_task: None,
            _subscriptions: subscriptions,
        };
        if root.is_some() {
            this.set_root(root, window, cx);
        }
        // A window that opens on another device's workspace or a bot chat.
        this.sync_agent_surface_location(window, cx);
        this
    }

    /// Point the surfaces at what the window shows: the active terminal page's
    /// folder in Terminal mode, or the conversation's / project's folder.
    fn sync_surfaces(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_terminal_mode(cx) {
            let (machine, dir) = self.terminal_workspace.read(cx).active_location();
            let location = crate::surfaces::SurfaceContext {
                machine,
                project: dir.clone(),
                project_folder: dir,
                ..Default::default()
            };
            self.surfaces.update(cx, |surfaces, cx| surfaces.set_location(location, window, cx));
            return;
        }
        let (machine, dir) = self.conversation_location();
        let (project, bot, thread, bot_chat, active_thread, active_turn) = match self.mode {
            Mode::Agent => {
                let panel = self.agent_panel.read(cx);
                (
                    panel.conversation_project(),
                    self.active_bot.clone(),
                    self.active_remote_chat_thread,
                    self.active_bot_chat,
                    panel.active_thread_id(),
                    Some(panel.active_turn_row()),
                )
            }
            Mode::Editor => (self.root.clone(), None, None, false, None, None),
        };
        let location = crate::surfaces::SurfaceContext {
            machine,
            project: dir,
            project_folder: project,
            bot,
            thread,
            bot_chat,
            active_thread,
            active_turn,
            ..Default::default()
        };
        self.surfaces.update(cx, |surfaces, cx| surfaces.set_location(location, window, cx));
    }

    fn conversation_location(&self) -> (Option<String>, Option<PathBuf>) {
        match &self.remote {
            Some((machine, dir)) => (Some(machine.clone()), dir.clone()),
            None => (None, self.shown_dir()),
        }
    }

    /// The folder the file tree, surfaces and git status show.
    fn shown_dir(&self) -> Option<PathBuf> {
        self.work_dir.clone().or_else(|| self.root.clone())
    }

    /// Show a thread's worktree in place of the project, or (`None`) the
    /// project again.
    fn set_work_dir(&mut self, work_dir: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.work_dir = work_dir;
        let dir = self.shown_dir();
        self.git = RepoSnapshot::default();
        self.file_tree.update(cx, |tree, cx| tree.set_root(dir, cx));
        self.sync_surfaces(window, cx);
    }

    fn set_root(&mut self, root: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        self.set_location(None, root, window, cx);
    }

    fn set_location(&mut self, machine: Option<String>, root: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == Mode::Editor {
            self.remote = machine.as_ref().map(|id| (id.clone(), root.clone()));
        }
        self.root = root.clone();
        self.work_dir = None;
        self.tabs.clear();
        self.active_tab = None;
        self.git = RepoSnapshot::default();
        self.file_tree
            .update(cx, |tree, cx| tree.set_location(machine.clone(), root.clone(), cx));
        if self.mode == Mode::Agent {
            self.agent_panel
                .update(cx, |panel, cx| panel.set_project(root.clone(), cx));
        }
        self.sync_surfaces(window, cx);

        let app = match self.mode {
            Mode::Agent => "CodeAny",
            Mode::Editor => t("CodeAny Editor"),
        };
        let title = root
            .as_ref()
            .map(|r| format!("{} — {app}", crate::threads::project_label(r)))
            .unwrap_or_else(|| app.into());
        window.set_window_title(&title);

        self._poll_task = root.map(|_| {
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    let Ok(root) = this.read_with(cx, |this, _| this.shown_dir()) else {
                        break;
                    };
                    let Some(root) = root else { break };
                    // Only the editor shows the file tree; its folders are
                    // read here, off the UI thread, with the git status.
                    let dirs = this
                        .read_with(cx, |this, cx| {
                            (this.mode == Mode::Editor && machine.is_none()).then(|| this.file_tree.read(cx).loaded_dirs())
                        })
                        .ok()
                        .flatten();
                    let machine = machine.clone();
                    let (snapshot, listing) = cx
                        .background_executor()
                        .spawn(async move { (git::snapshot(machine.as_deref(), &root), dirs.map(FileTree::read_dirs)) })
                        .await;
                    let alive = this.update_in(cx, |this, window, cx| {
                        this.apply_snapshot(snapshot.unwrap_or_default(), listing, window, cx);
                    });
                    if alive.is_err() {
                        break;
                    }
                    cx.background_executor().timer(POLL_INTERVAL).await;
                }
            })
        });
        cx.notify();
    }

    /// Bring the tree, git panel and clean tabs up to date with the disk.
    fn apply_snapshot(
        &mut self,
        snapshot: RepoSnapshot,
        listing: Option<crate::file_tree::Listing>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let changed = snapshot != self.git;
        self.git = snapshot.clone();
        self.file_tree.update(cx, |tree, cx| {
            tree.set_git(snapshot, cx);
            if let Some(listing) = listing {
                tree.apply_listing(listing, cx);
            }
        });
        if changed {
            self.surfaces.update(cx, |surfaces, cx| surfaces.refresh(window, cx));
        }
        self.reload_changed_tabs(window, cx);
        // Nothing new on disk: nothing to redraw.
        if changed {
            cx.notify();
        }
    }

    fn reload_changed_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for tab in &mut self.tabs {
            // A file on another device is read when it is opened.
            if tab.dirty || tab.machine.is_some() {
                continue;
            }
            let TabContent::Editor(editor) = &tab.content else {
                continue;
            };
            let current = modified_at(&tab.path);
            if current.is_none() || current == tab.modified_at {
                continue;
            }
            tab.modified_at = current;
            if let Ok(text) = load_text(&tab.path) {
                editor.update(cx, |editor, cx| {
                    let position = editor.cursor_position();
                    editor.set_value(text, window, cx);
                    editor.set_cursor_position(position, window, cx);
                });
            }
        }
    }

    /// An editor on `text`, and what marks its tab dirty when it changes.
    fn editor_content(path: &Path, text: String, window: &mut Window, cx: &mut Context<Self>) -> (TabContent, Option<Subscription>) {
        let language = language_for(path);
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(language)
                .line_number(true)
        });
        editor.update(cx, |editor, cx| editor.set_value(text, window, cx));
        let subscription = cx.subscribe(&editor, |this, editor, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                if let Some(tab) = this.tabs.iter_mut().find(|tab| {
                    matches!(&tab.content, TabContent::Editor(e) if *e == editor)
                }) {
                    if !tab.dirty {
                        tab.dirty = true;
                        cx.notify();
                    }
                }
            }
        });
        (TabContent::Editor(editor), Some(subscription))
    }

    /// Open a file of `machine` (`None`: this one) in a tab.
    fn open_file(&mut self, machine: Option<String>, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.tabs.iter().position(|tab| tab.path == path && tab.machine == machine) {
            self.activate_tab(ix, window, cx);
            return;
        }

        let (content, subscription) = match &machine {
            None => match load_text(&path) {
                Ok(text) => Self::editor_content(&path, text, window, cx),
                Err(message) => (TabContent::Message(message), None),
            },
            // It arrives from its device below.
            Some(_) => (TabContent::Message(t("Loading…").into()), None),
        };

        let ix = self.active_tab.map(|ix| ix + 1).unwrap_or(self.tabs.len());
        self.tabs.insert(
            ix,
            EditorTab {
                modified_at: if machine.is_none() { modified_at(&path) } else { None },
                machine: machine.clone(),
                path: path.clone(),
                content,
                dirty: false,
                _subscription: subscription,
            },
        );
        self.activate_tab(ix, window, cx);

        let Some(machine) = machine else { return };
        cx.spawn_in(window, async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn({
                    let (machine, path) = (machine.clone(), path.clone());
                    async move { load_remote_text(&machine, &path) }
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                // Closed meanwhile.
                let Some(ix) = this.tabs.iter().position(|tab| tab.path == path && tab.machine.as_ref() == Some(&machine)) else {
                    return;
                };
                let (content, subscription) = match loaded {
                    Ok(text) => Self::editor_content(&path, text, window, cx),
                    Err(message) => (TabContent::Message(message), None),
                };
                this.tabs[ix].content = content;
                this.tabs[ix]._subscription = subscription;
                if this.active_tab == Some(ix) {
                    this.activate_tab(ix, window, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn activate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        self.active_tab = Some(ix);
        let path = tab.path.clone();
        if let TabContent::Editor(editor) = &tab.content {
            editor.read(cx).focus_handle(cx).focus(window, cx);
        }
        self.file_tree
            .update(cx, |tree, cx| tree.select_path(&path, cx));
        cx.notify();
    }

    fn close_tab_at(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        self.tabs.remove(ix);
        self.active_tab = match self.active_tab {
            _ if self.tabs.is_empty() => None,
            Some(active) if active > ix => Some(active - 1),
            Some(active) if active == ix => Some(ix.min(self.tabs.len() - 1)),
            other => other,
        };
        if let Some(active) = self.active_tab {
            self.activate_tab(active, window, cx);
        } else {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    fn open_folder(&mut self, _: &OpenFolder, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t("Open").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.set_root(Some(path), window, cx))
                .ok();
        })
        .detach();
    }

    fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == Mode::Agent {
            self.surfaces.update(cx, |surfaces, cx| {
                surfaces.save_active(window, cx);
            });
            return;
        }
        let Some(tab) = self.active_tab.and_then(|ix| self.tabs.get_mut(ix)) else {
            return;
        };
        let TabContent::Editor(editor) = &tab.content else {
            return;
        };
        let text = editor.read(cx).value();
        let (machine, path) = (tab.machine.clone(), tab.path.clone());
        let Some(machine) = machine else {
            let saved = std::fs::write(&path, text.as_bytes()).map_err(|err| err.to_string());
            self.saved(None, path, saved, window, cx);
            return;
        };
        // Its device writes it; the tab stays dirty until that is done.
        cx.spawn_in(window, async move |this, cx| {
            let saved = cx
                .background_executor()
                .spawn({
                    let (machine, path) = (machine.clone(), path.clone());
                    async move { save_remote_text(&machine, &path, &text) }
                })
                .await;
            this.update_in(cx, |this, window, cx| this.saved(Some(machine), path, saved, window, cx)).ok();
        })
        .detach();
    }

    /// A save ended: the tab is clean, or the window says why not.
    fn saved(&mut self, machine: Option<String>, path: PathBuf, result: Result<(), String>, window: &mut Window, cx: &mut Context<Self>) {
        match result {
            Ok(()) => {
                if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.path == path && tab.machine == machine) {
                    tab.dirty = false;
                    if machine.is_none() {
                        tab.modified_at = modified_at(&path);
                    }
                }
                self.surfaces.update(cx, |surfaces, cx| surfaces.refresh(window, cx));
            }
            Err(err) => {
                let message = tf("Failed to save {path}: {err}", &[("path", path.display().to_string()), ("err", err)]);
                let message: SharedString = message.into();
                window.push_notification(
                    Notification::new()
                        .with_type(NotificationType::Error)
                        .content(move |_, _, _| div().text_size(TEXT).child(message.clone()).into_any_element()),
                    cx,
                );
            }
        }
        cx.notify();
    }

    fn active_terminal_tab(&self, cx: &App) -> Option<String> {
        (self.mode == Mode::Agent)
            .then(|| self.agent_panel.read(cx).active_terminal_tab())
            .flatten()
    }

    fn is_terminal_mode(&self, cx: &App) -> bool {
        self.active_terminal_tab(cx).is_some()
    }

    fn sync_terminal_workspace_context(&self, cx: &mut Context<Self>) {
        let (ws_id, machine) = {
            let panel = self.agent_panel.read(cx);
            (panel.active_workspace_id(), panel.workspace_machine())
        };
        let default_cwd = self.root.clone();
        self.terminal_workspace.update(cx, |tw, cx| {
            tw.sync_workspace_context(ws_id, machine, default_cwd, cx);
        });
    }

    fn enter_terminal_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_terminal_workspace_context(cx);
        let existing_tab = self
            .terminal_workspace
            .read(cx)
            .current_workspace()
            .and_then(|ws| ws.active_tab_id());
        if let Some(tab_id) = existing_tab {
            self.terminal_workspace
                .update(cx, |tw, cx| tw.activate_tab(&tab_id, window, cx));
            self.agent_panel
                .update(cx, |panel, cx| panel.open_terminal_tab(tab_id, cx));
        } else {
            self.terminal_workspace
                .update(cx, |tw, cx| tw.create_new_tab(window, cx));
        }
        self.sync_surfaces(window, cx);
        cx.notify();
    }

    fn close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_terminal_mode(cx) {
            let closed_pane = self
                .terminal_workspace
                .update(cx, |tw, cx| tw.close_focused_pane_only(window, cx));
            if closed_pane {
                return;
            }
            // Sole pane: close the top tab while keeping the PTY alive in the background.
            self.agent_panel.update(cx, |panel, cx| panel.close_tab(None, window, cx));
            return;
        }
        if self.mode == Mode::Agent {
            self.agent_panel.update(cx, |panel, cx| panel.close_tab(None, window, cx));
            return;
        }
        if let Some(ix) = self.active_tab {
            self.close_tab_at(ix, window, cx);
        }
    }

    fn toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.show_sidebar = !self.show_sidebar;
        self.sync_chrome(cx);
        cx.notify();
    }

    /// Hand the header's left controls to the panel, which shows them when
    /// expanded over the conversation.
    fn sync_chrome(&self, cx: &mut Context<Self>) {
        let navigation = (self.mode == Mode::Agent).then(|| {
            let panel = self.agent_panel.read(cx);
            (panel.can_navigate(false), panel.can_navigate(true))
        });
        let chrome = crate::surface_host::Chrome { sidebar_hidden: !self.show_sidebar, navigation };
        self.surfaces.update(cx, |surfaces, cx| surfaces.set_chrome(chrome, cx));
    }

    fn toggle_git_panel(&mut self, _: &ToggleGitPanel, window: &mut Window, cx: &mut Context<Self>) {
        self.surfaces.update(cx, |surfaces, cx| surfaces.toggle("diff", window, cx));
    }

    fn sync_agent_surface_location(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != Mode::Agent {
            return;
        }
        if self.is_terminal_mode(cx) {
            self.sync_surfaces(window, cx);
            return;
        }
        let (work_dir, remote, active_bot, active_remote_chat_thread, bot_chat, active_thread_id) = {
            let panel = self.agent_panel.read(cx);
            (
                panel.work_dir(),
                panel.remote_location(),
                panel.active_bot().map(|b| b.id),
                panel.active_remote_chat_thread_id(),
                panel.active_chat_has_bots(),
                panel.active_thread_id(),
            )
        };
        let mut sync = false;
        if remote != self.remote {
            self.remote = remote;
            sync = true;
        }
        if active_bot != self.active_bot || bot_chat != self.active_bot_chat {
            self.active_bot = active_bot;
            self.active_bot_chat = bot_chat;
            self.overview_model_picker = false;
            self.overview_access_picker = false;
            sync = true;
        }
        if active_remote_chat_thread != self.active_remote_chat_thread {
            self.active_remote_chat_thread = active_remote_chat_thread;
            sync = true;
        }
        if active_thread_id != self.active_thread_id {
            self.active_thread_id = active_thread_id;
            sync = true;
        }
        if work_dir != self.work_dir {
            self.set_work_dir(work_dir, window, cx);
        } else if sync {
            self.sync_surfaces(window, cx);
        }
    }

    fn toggle_terminal(&mut self, _: &ToggleTerminal, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_agent_surface_location(window, cx);
        self.surfaces.update(cx, |surfaces, cx| surfaces.toggle("terminal", window, cx));
    }

    fn toggle_thread_map(&mut self, _: &ToggleThreadMap, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_agent_surface_location(window, cx);
        self.surfaces.update(cx, |surfaces, cx| surfaces.toggle("thread-map", window, cx));
    }

    fn open_surface(&mut self, _: &OpenSurface, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_agent_surface_location(window, cx);
        self.surfaces.update(cx, |surfaces, cx| surfaces.show_launcher(window, cx));
    }

    fn refresh_project(&mut self, _: &RefreshProject, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(root) = &self.root {
            cx.remove_asset::<crate::project_avatar::ProjectLogo>(root);
        }
        self.file_tree.update(cx, |tree, cx| tree.refresh(cx));
        self.surfaces.update(cx, |surfaces, cx| surfaces.refresh(window, cx));
        cx.notify();
    }

    fn relative_path(&self, path: &Path) -> String {
        self.root
            .as_ref()
            .and_then(|root| crate::paths::remote_strip_prefix(path, root))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| path.display().to_string())
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        div()
            .id("tab-bar")
            .h(px(34.))
            .flex_none()
            .flex()
            .overflow_x_scroll()
            .bg(theme.tab_bar)
            .border_b_1()
            .border_color(theme.border)
            .children(self.tabs.iter().enumerate().map(|(ix, tab)| {
                let active = self.active_tab == Some(ix);
                let name: SharedString = crate::paths::remote_file_name(&tab.path)
                    .unwrap_or_default()
                    .into();
                let status = self.git.statuses.get(&tab.path).copied().filter(|_| tab.machine.is_none());
                div()
                    .id(ix)
                    .group("tab")
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_1()
                    .h_full()
                    .pl_3()
                    .pr_1()
                    .text_size(TEXT)
                    .border_r_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .when(active, |this| {
                        this.bg(theme.background).text_color(theme.foreground)
                    })
                    .when(!active, |this| this.text_color(theme.muted_foreground))
                    .child(
                        div()
                            .when_some(status, |this, status| {
                                this.text_color(match status {
                                    git::FileStatus::Untracked | git::FileStatus::Added => {
                                        theme.success
                                    }
                                    git::FileStatus::Deleted | git::FileStatus::Conflicted => {
                                        theme.danger
                                    }
                                    _ => theme.warning,
                                })
                            })
                            .child(name),
                    )
                    .child(
                        div()
                            .size(rems(1.5))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .hover(|this| this.bg(theme.list_hover))
                            .map(|this| {
                                if tab.dirty {
                                    this.child(div().size(px(8.)).rounded_full().bg(theme.foreground.opacity(0.7)))
                                } else {
                                    this.child(
                                        Icon::new(IconName::X)
                                            .size(ICON)
                                            .text_color(theme.muted_foreground),
                                    )
                                    .invisible()
                                    .when(active, |this| this.visible())
                                    .group_hover("tab", |this| this.visible())
                                }
                            })
                            .id(("close-tab", ix))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab_at(ix, window, cx);
                            })),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_tab(ix, window, cx)
                    }))
            }))
    }

    fn render_editor_area(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(tab) = self.active_tab.and_then(|ix| self.tabs.get(ix)) else {
            return self.render_welcome(cx).into_any_element();
        };

        let body = match &tab.content {
            TabContent::Editor(editor) => div()
                .flex_1()
                .min_h_0()
                .child(
                    Editor::new(editor)
                        .bordered(false)
                        .appearance(false)
                        .h_full(),
                )
                .into_any_element(),
            TabContent::Message(message) => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.muted_foreground)
                .child(message.clone())
                .into_any_element(),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .child(self.render_tab_bar(cx))
            .child(
                div()
                    .h(px(24.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_3()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(self.relative_path(&tab.path).replace('/', " › ")),
            )
            .child(body)
            .into_any_element()
    }

    fn render_welcome(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let shortcut = |keys: &'static str, label: &'static str| {
            div()
                .flex()
                .justify_between()
                .w(px(280.))
                .text_size(TEXT)
                .child(div().text_color(theme.muted_foreground).child(t(label)))
                .child(div().text_color(theme.foreground).child(keys))
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .bg(theme.background)
            .child(
                div()
                    .text_size(TEXT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child("CodeAny"),
            )
            .when(self.root.is_none(), |this| {
                this.child(
                    Button::new("open-folder")
                        .primary()
                        .app_label(t("Open Folder…"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_folder(&OpenFolder, window, cx)
                        })),
                )
            })
            .child(
                div()
                    .mt_4()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(shortcut("⌘O", "Open Folder"))
                    .child(shortcut("⌘S", "Save"))
                    .child(shortcut("⌘B", "Toggle Sidebar"))
                    .child(shortcut("⌘⇧G", "Toggle Git Changes"))
                    .child(shortcut("⌘J / ⌃`", "Toggle Terminal")),
            )
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let active = self.active_tab.and_then(|ix| self.tabs.get(ix));
        let cursor = active.and_then(|tab| match &tab.content {
            TabContent::Editor(editor) => {
                let position = editor.read(cx).cursor_position();
                Some(tf("Ln {line}, Col {col}", &[("line", (position.line + 1).to_string()), ("col", (position.character + 1).to_string())]))
            }
            TabContent::Message(_) => None,
        });
        let language = active.map(|tab| language_for(&tab.path));

        div()
            .h(px(26.))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .px_2()
            .text_size(TEXT)
            .bg(theme.title_bar)
            .border_t_1()
            .border_color(theme.border)
            .text_color(theme.muted_foreground)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .when_some(self.git.branch.clone(), |this, branch| {
                        this.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(Icon::new(IconName::GitBranch).size(ICON))
                                .child(branch),
                        )
                    })
                    .when(!self.git.statuses.is_empty(), |this| {
                        this.child(tf("{n} changed", &[("n", self.git.statuses.len().to_string())]))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .when_some(cursor, |this, cursor| this.child(cursor))
                    .when_some(language, |this, language| this.child(language)),
            )
    }

}


impl Workspace {
    fn on_agent_event(
        &mut self,
        _: &Entity<AgentPanel>,
        event: &AgentPanelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            AgentPanelEvent::OpenFile { machine, path } => {
                // A file the conversation names is on the device it runs on.
                let (default_machine, root) = match self.remote.clone() {
                    Some((machine, dir)) => (Some(machine), dir),
                    None => (None, self.shown_dir()),
                };
                let machine = machine.clone().or(default_machine);
                let path = match (&root, !crate::paths::is_any_absolute(path)) {
                    (Some(root), true) => crate::paths::remote_join(root, &path.to_string_lossy()),
                    _ => path.clone(),
                };
                if self.overview_open {
                    self.set_overview_open(false, cx);
                }
                self.preview_or_open_file(machine, path, window, cx);
            }
            AgentPanelEvent::OpenDirectory { machine, path } => {
                let (default_machine, root) = match self.remote.clone() {
                    Some((machine, dir)) => (Some(machine), dir),
                    None => (None, self.shown_dir()),
                };
                let machine = machine.clone().or(default_machine);
                let path = match (&root, !crate::paths::is_any_absolute(path)) {
                    (Some(root), true) => crate::paths::remote_join(root, &path.to_string_lossy()),
                    _ => path.clone(),
                };
                if self.overview_open {
                    self.set_overview_open(false, cx);
                }
                match self.mode {
                    Mode::Agent => {
                        self.surfaces.update(cx, |surfaces, cx| {
                            surfaces.open_directory(machine, path, window, cx);
                        });
                    }
                    Mode::Editor => {
                        self.show_sidebar = true;
                        self.file_tree.update(cx, |tree, cx| {
                            if self.root.as_ref().is_some_and(|root| machine.is_none() && path.starts_with(root)) {
                                tree.reveal_dir(&path, cx);
                            } else {
                                tree.set_title_project(None, cx);
                                tree.set_location(machine, Some(path), cx);
                            }
                        });
                        cx.notify();
                    }
                }
            }
            AgentPanelEvent::OpenUrl { machine, url } => {
                if self.overview_open {
                    self.set_overview_open(false, cx);
                }
                let default_machine = self.remote.as_ref().map(|(m, _)| m.clone());
                let machine = machine.clone().or(default_machine);
                self.surfaces.update(cx, |surfaces, cx| {
                    surfaces.open_url_on(machine, url.clone(), window, cx);
                });
            }
            AgentPanelEvent::OpenGenerativeUi { thread_id, title, card } => {
                if self.overview_open {
                    self.set_overview_open(false, cx);
                }
                self.surfaces.update(cx, |surfaces, cx| {
                    surfaces.open_generative_ui(*thread_id, title.clone(), card.clone(), window, cx);
                });
            }
            AgentPanelEvent::SwitchProject(project) => {
                if *project != self.root {
                    let (remote, active_bot, active_remote_chat_thread, bot_chat, active_thread_id) = {
                        let panel = self.agent_panel.read(cx);
                        (
                            panel.remote_location(),
                            panel.active_bot().map(|b| b.id),
                            panel.active_remote_chat_thread_id(),
                            panel.active_chat_has_bots(),
                            panel.active_thread_id(),
                        )
                    };
                    self.remote = remote;
                    self.active_bot = active_bot;
                    self.active_remote_chat_thread = active_remote_chat_thread;
                    self.active_bot_chat = bot_chat;
                    self.active_thread_id = active_thread_id;
                    self.set_root(project.clone(), window, cx);
                }
            }
            AgentPanelEvent::ActivateTerminalTab(tab_id) => {
                let tab_id = tab_id.clone();
                self.sync_terminal_workspace_context(cx);
                let ok = self
                    .terminal_workspace
                    .update(cx, |tw, cx| tw.activate_tab(&tab_id, window, cx));
                if !ok {
                    self.agent_panel.update(cx, |panel, cx| {
                        panel.remove_terminal_tabs(&[tab_id], window, cx);
                    });
                }
                self.sync_surfaces(window, cx);
                cx.notify();
            }
            AgentPanelEvent::OpenProjectInEditor { machine, project } => {
                self.show_editor_window(machine.clone(), Some(project.clone()), true, window, cx);
            }
            AgentPanelEvent::OpenAgentSettings(machine) => {
                if self.overview_open {
                    self.set_overview_open(false, cx);
                }
                let machine = machine.clone();
                self.settings
                    .update(cx, |settings, cx| settings.show_agents_for(machine, cx));
                self.open_settings_dialog(window, cx);
            }
            AgentPanelEvent::OpenCloudAgentSettings(machine) => {
                if self.overview_open {
                    self.set_overview_open(false, cx);
                }
                let machine = machine.clone();
                self.settings
                    .update(cx, |settings, cx| settings.show_cloud_agents_for(machine, cx));
                self.open_settings_dialog(window, cx);
            }
            AgentPanelEvent::OpenGrokBotSettings(machine) => {
                if self.overview_open {
                    self.set_overview_open(false, cx);
                }
                let machine = machine.clone();
                self.settings
                    .update(cx, |settings, cx| settings.show_grok_bots_for(machine, cx));
                self.open_settings_dialog(window, cx);
            }
            AgentPanelEvent::OpenAutomationSettings(machine) => {
                if self.overview_open {
                    self.set_overview_open(false, cx);
                }
                let machine = machine.clone();
                self.settings
                    .update(cx, |settings, cx| settings.show_automation(machine, cx));
                self.open_settings_dialog(window, cx);
            }
            AgentPanelEvent::OpenWorkspaceSettings => {
                let machine = self.agent_panel.read(cx).workspace_machine();
                self.settings.update(cx, |settings, cx| {
                    settings.reset_device_filters(machine, cx);
                    settings.show_workspaces(cx);
                });
                self.open_settings_dialog(window, cx);
            }
            AgentPanelEvent::CloseOverview => {
                self.set_overview_open(false, cx);
            }
            AgentPanelEvent::OpenOverviewModelPicker => {
                let opened = self.agent_panel.update(cx, |panel, cx| panel.open_overview_picker(window, cx));
                if opened {
                    self.overview_open = true;
                    self.overview_model_picker = true;
                    self.overview_access_picker = false;
                    cx.notify();
                } else {
                    let machine = self.agent_panel.read(cx).workspace_machine();
                    self.settings
                        .update(cx, |settings, cx| settings.show_agents_for(machine, cx));
                    self.open_settings_dialog(window, cx);
                }
            }
            AgentPanelEvent::OpenTask(id) => {
                let id = id.clone();
                self.settings.update(cx, |settings, cx| {
                    settings.show_tasks(cx);
                    settings.edit_task(&id, window, cx);
                });
                self.open_settings_dialog(window, cx);
            }
            AgentPanelEvent::RunInTerminal { machine, command } => {
                if self.overview_open {
                    self.set_overview_open(false, cx);
                }
                self.surfaces.update(cx, |surfaces, cx| {
                    surfaces.run_in_terminal(machine.clone(), command.as_deref(), window, cx);
                });
            }
            AgentPanelEvent::ShowAgentOperation(title, terminal) => {
                window.close_dialog(cx);
                self.surfaces.update(cx, |surfaces, cx| {
                    surfaces.show_terminal_session(title.clone(), terminal.clone(), window, cx);
                });
            }
            AgentPanelEvent::TasksChanged => {
                self.settings.update(cx, |_, cx| cx.notify());
                cx.notify();
            }
            #[cfg(feature = "artifacts")]
            AgentPanelEvent::OpenArtifacts => {
                self.surfaces.update(cx, |surfaces, cx| surfaces.open("artifacts", window, cx));
            }
            AgentPanelEvent::TurnFinished => {
                self.file_tree.update(cx, |tree, cx| tree.refresh(cx));
                self.surfaces.update(cx, |surfaces, cx| surfaces.refresh(window, cx));
            }
            AgentPanelEvent::ScrollTurnChanged(top) => {
                let top = *top;
                self.surfaces.update(cx, |surfaces, cx| surfaces.set_active_turn(top, window, cx));
            }
        }
    }

    /// Preview a file in the side panel when in Agent mode, or open it in an
    /// editor tab when in an Editor window.
    fn preview_or_open_file(&mut self, machine: Option<String>, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        match self.mode {
            Mode::Agent => {
                self.surfaces.update(cx, |surfaces, cx| {
                    surfaces.preview_file(machine, path, window, cx);
                });
            }
            Mode::Editor => self.open_file(machine, path, window, cx),
        }
    }

    /// Open a file in the editor: here in an editor window, or in the main
    /// window's editor window.
    fn show_file(&mut self, machine: Option<String>, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        match self.mode {
            Mode::Editor => self.open_file(machine, path, window, cx),
            Mode::Agent => {
                if let Some((handle, editor)) = self.ensure_editor_window(window, cx) {
                    let _ = handle.update(cx, |_, window, cx| {
                        editor.update(cx, |editor, cx| editor.open_file(machine, path, window, cx))
                    });
                }
            }
        }
    }

    /// Bring up this project's editor window, opening it when there is none.
    fn ensure_editor_window(&mut self, window: &Window, cx: &mut Context<Self>) -> Option<(AnyWindowHandle, Entity<Workspace>)> {
        self.show_editor_window(None, self.root.clone(), false, window, cx)
    }

    fn show_editor_window(
        &mut self,
        machine: Option<String>,
        root: Option<PathBuf>,
        exact_project: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<(AnyWindowHandle, Entity<Workspace>)> {
        if let Some((handle, editor)) = &self.editor_window
            && let Some(editor) = editor.upgrade()
        {
            let handle = *handle;
            let editor_state = editor.read(cx);
            let same_location = editor_state.conversation_location() == (machine.clone(), root.clone());
            let dirty = editor_state.tabs.iter().any(|tab| tab.dirty);
            if same_location || !dirty || !exact_project {
                let shown = handle.update(cx, |_, window, cx| {
                    window.activate_window();
                    if !same_location && !dirty {
                        editor.update(cx, |editor, cx| {
                            editor.set_location(machine.clone(), root.clone(), window, cx);
                        });
                    }
                });
                if shown.is_ok() {
                    return Some((handle, editor));
                }
            }
        }

        self.open_editor_window(machine, root, window, cx)
    }

    fn open_editor_window(
        &mut self,
        machine: Option<String>,
        root: Option<PathBuf>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<(AnyWindowHandle, Entity<Workspace>)> {
        let main = (window.window_handle(), cx.entity().downgrade());
        let agent_panel = self.agent_panel.clone();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(1280.), px(820.)), cx)),
            window_min_size: Some(minimum_window_size()),
            titlebar: Some(TitlebarOptions {
                title: Some(t("CodeAny Editor").into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(14.), px(13.))),
            }),
            window_decorations: window_decorations(),
            ..Default::default()
        };
        let (handle, editor) = gpui_kit::open_window(options, cx, move |window, cx| {
            crate::style::apply(window, cx);
            cx.new(|cx| Workspace::new_editor(machine, root, main, agent_panel, window, cx))
        })
        .ok()?;
        self.editor_window = Some((handle, editor.downgrade()));
        Some((handle, editor))
    }

    /// ⌘E: from the main window, its editor window; from an editor window, back to the main one.
    fn open_editor(&mut self, _: &OpenEditor, window: &mut Window, cx: &mut Context<Self>) {
        match self.mode {
            Mode::Agent => {
                self.ensure_editor_window(window, cx);
            }
            Mode::Editor => self.with_main_window(cx, |_, _, _| {}),
        }
    }

    /// Activate the main window and run `f` on it, from an editor window.
    fn with_main_window(
        &self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
    ) {
        let Some((handle, main)) = self.main_window.clone() else { return };
        let Some(main) = main.upgrade() else { return };
        let _ = handle.update(cx, |_, window, cx| {
            window.activate_window();
            main.update(cx, |main, cx| f(main, window, cx));
        });
    }

    fn open_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        let machine = self.agent_panel.read(cx).workspace_machine();
        self.settings.update(cx, |settings, cx| settings.reset_device_filters(machine, cx));
        self.open_settings_dialog(window, cx);
    }

    fn open_settings_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = self.settings.clone();
        window.open_dialog(cx, move |dialog, window, _| {
            // Centre it vertically; the dialog snaps up itself when it overflows.
            let top = ((window.viewport_size().height - px(crate::settings::HEIGHT)) / 2.).max(px(24.));
            dialog
                .w(px(crate::settings::WIDTH))
                .margin_top(top)
                .p_0()
                // The settings view draws its own background, border and
                // corners; the dialog's would peek out around them.
                .bg(gpui_kit::transparent_black())
                .border_0()
                // Enter belongs to the input it is typed in; it must not
                // take the dialog's "OK" and close the settings.
                .on_ok(|_, _, _| false)
                .close_button(false)
                .child(settings.clone())
        });
    }

    fn open_usage(&mut self, _: &OpenUsage, window: &mut Window, cx: &mut Context<Self>) {
        let usage = self.usage_panel.clone();
        usage.update(cx, |panel, cx| panel.refresh(false, cx));
        window.open_dialog(cx, move |dialog, window, _| {
            let top = ((window.viewport_size().height - px(crate::usage_panel::HEIGHT)) / 2.).max(px(24.));
            dialog
                .w(px(crate::usage_panel::WIDTH))
                .margin_top(top)
                .p_0()
                .bg(gpui_kit::transparent_black())
                .border_0()
                .on_ok(|_, _, _| false)
                .close_button(false)
                .child(usage.clone())
        });
    }

    /// Open the search palette, or close it when it is already open.
    fn search(&mut self, _: &Search, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            window.close_dialog(cx);
            return;
        }
        let command = |label: &'static str, icon: IconName, action: Box<dyn Action>| search_palette::Item {
            icon,
            label: t(label).into(),
            agent: None,
            bot_avatar: None,
            detail: None,
            shortcut: Kbd::binding_for_action(action.as_ref(), Some("Workspace"), window),
            target: Target::Action(action),
            updated_at: 0,
        };
        let quick_action = |label, icon, target| search_palette::Item {
            label,
            icon,
            agent: None,
            bot_avatar: None,
            detail: None,
            shortcut: None,
            target,
            updated_at: 0,
        };
        let panel = self.agent_panel.read(cx);
        let mut commands = Vec::new();
        if let Some(project) = panel.draft_project() {
            let mut current = command("New Thread", IconName::SquarePen, Box::new(NewThread));
            current.label = tf("New thread in {project}", &[("project", crate::threads::project_label(&project))]);
            commands.push(current);
        }
        commands.extend([
            quick_action(t("New thread in another project…").into(), IconName::SquarePen, Target::ChooseThreadProject),
            quick_action(t("New thread without a project").into(), IconName::MessageSquare, Target::NewThreadInProject(None)),
            quick_action(t("New project").into(), IconName::FolderPlus, Target::NewProject),
            command("Usage…", IconName::ChartArea, Box::new(OpenUsage)),
            command("Settings…", IconName::Settings, Box::new(OpenSettings)),
        ]);
        let quick_count = commands.len();
        let in_terminal = self.is_terminal_mode(cx);
        if in_terminal {
            let term_cmd = |label: &'static str, icon: IconName, action: Box<dyn Action>| search_palette::Item {
                icon,
                label: t(label).into(),
                agent: None,
                bot_avatar: None,
                detail: None,
                shortcut: Kbd::binding_for_action(action.as_ref(), Some("TerminalWorkspace"), window),
                target: Target::Action(action),
                updated_at: 0,
            };
            commands.extend([
                term_cmd("New Page", IconName::Plus, Box::new(NewTerminalPage)),
                term_cmd("Split Right", IconName::Columns2, Box::new(SplitPaneRight)),
                term_cmd("Split Down", IconName::Rows2, Box::new(SplitPaneDown)),
                term_cmd("Toggle Zoom Pane", IconName::Maximize, Box::new(ToggleZoomPane)),
                term_cmd("Equalize Panes", IconName::LayoutGrid, Box::new(EqualizePanes)),
            ]);
        } else {
            commands.push(quick_action(
                t("Switch to Terminal").into(),
                IconName::SquareTerminal,
                Target::OpenTerminalMode,
            ));
        }
        commands.extend([
            quick_action(t("Change theme").into(), IconName::Palette, Target::ChangeTheme),
            command("Open Folder…", IconName::FolderOpen, Box::new(OpenFolder)),
            command("Open Editor Window", IconName::Code, Box::new(OpenEditor)),
            command("Toggle Sidebar", IconName::PanelLeft, Box::new(ToggleSidebar)),
            command("Toggle Terminal", IconName::SquareTerminal, Box::new(ToggleTerminal)),
            command("Toggle Git Changes", IconName::GitCompare, Box::new(ToggleGitPanel)),
            command("Toggle Thread Map", IconName::GitBranch, Box::new(ToggleThreadMap)),
            command("Open a Surface…", IconName::PanelRight, Box::new(OpenSurface)),
            command("Save", IconName::Save, Box::new(Save)),
            command("Close Tab", IconName::X, Box::new(CloseTab)),
            command("Refresh", IconName::RefreshCw, Box::new(RefreshProject)),
        ]);
        let threads = panel.threads();
        let local_device = crate::remote::this_name();
        let workspace_projects = panel.device_projects();
        let projects: Vec<PathBuf> = if workspace_projects.is_empty() {
            panel.recent_projects().to_vec()
        } else {
            workspace_projects
        };
        let project_count = projects.len();
        let bot_items = panel.search_bot_items();
        let others = threads
            .iter()
            // Bot private chats, group chats, and member work live under the Bots tab.
            .filter(|thread| thread.member_of.is_none() && !thread.is_bot_space() && panel.is_visible_thread(thread))
            .map(|thread| {
                let device = match thread.machine.as_deref() {
                    Some(id) => panel.machine_name(id, thread.machine_name.as_deref()),
                    None => local_device.clone(),
                };
                let project = thread.project.as_ref().map(|path| crate::threads::project_label(path));
                let mode = project.as_ref().map(|_| {
                    t(if thread.worktree.is_some() { "Worktree" } else { "Current folder" }).to_string()
                });
                let mut context = vec![device, project.unwrap_or_else(|| t("No project").into())];
                context.extend(mode);
                context.extend(panel.thread_branch(thread));
                search_palette::thread_item(thread, context.join(" · "))
            })
            .chain(
                projects
                    .into_iter()
                    .enumerate()
                    .map(|(ix, path)| search_palette::project_item(&path, (project_count - ix) as u64)),
            )
            .chain(bot_items)
            .chain(
                self.terminal_workspace
                    .read(cx)
                    .all_tabs_for_search()
                    .into_iter()
                    .map(|(tab_id, title, group, cwd)| {
                        search_palette::terminal_tab_item(tab_id, title, group, cwd)
                    }),
            )
            .collect();
        drop(threads);

        let palette = cx.new(|cx| SearchPalette::new(commands, Some(quick_count), others, window, cx));
        self.show_search_palette(palette, window, cx);
    }

    fn show_search_palette(
        &mut self,
        palette: Entity<SearchPalette>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._palette = Some(cx.subscribe_in(&palette, window, Self::on_palette_event));
        // Where a full-height palette's top would sit when centred.
        let height = window.viewport_size().height;
        let top = (height - (height * 0.7).min(px(search_palette::MAX_HEIGHT))) / 2.;
        let content = palette.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .w(px(search_palette::WIDTH))
                .margin_top(top)
                .p_0()
                .close_button(false)
                .on_ok(|_, _, _| false)
                .child(content.clone())
        });
        // The dialog takes focus as it opens; hand it to the search box after.
        window.defer(cx, move |window, cx| palette.update(cx, |palette, cx| palette.focus(window, cx)));
    }

    fn on_palette_event(
        &mut self,
        palette: &Entity<SearchPalette>,
        event: &SearchPaletteEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Close first: an action may open a dialog of its own.
        window.close_dialog(cx);
        self._palette = None;
        let SearchPaletteEvent::Pick(target) = event else {
            if let Some(previous) = palette.read(cx).previous() {
                self.show_search_palette(previous, window, cx);
            }
            return;
        };
        match target.clone() {
            Target::Action(action) => {
                self.focus_handle.focus(window, cx);
                window.dispatch_action(action, cx);
            }
            Target::ChooseThreadProject => {
                let panel = self.agent_panel.read(cx);
                let current = panel.draft_project();
                let options = panel
                    .device_projects()
                    .into_iter()
                    .filter(|path| Some(path) != current.as_ref())
                    .map(|path| {
                        let mut item = search_palette::project_item(&path, 0);
                        item.target = Target::NewThreadInProject(Some(path));
                        item
                    })
                    .collect();
                let new_project = search_palette::Item {
                    icon: IconName::FolderPlus,
                    agent: None,
                    bot_avatar: None,
                    label: t("New project").into(),
                    detail: None,
                    shortcut: None,
                    target: Target::NewProject,
                    updated_at: 0,
                };
                let picker = cx.new(|cx| {
                    SearchPalette::new(vec![new_project], None, options, window, cx)
                        .with_previous(palette.clone())
                });
                self.show_search_palette(picker, window, cx);
            }
            Target::NewThreadInProject(project) => match self.mode {
                Mode::Agent => self.agent_panel.update(cx, |panel, cx| {
                    panel.new_thread_in_project(project, window, cx);
                }),
                Mode::Editor => self.with_main_window(cx, move |main, window, cx| {
                    main.agent_panel.update(cx, |panel, cx| panel.new_thread_in_project(project, window, cx));
                }),
            },
            Target::NewProject => match self.mode {
                Mode::Agent => self.agent_panel.update(cx, |panel, cx| panel.open_project_dialog(None, window, cx)),
                Mode::Editor => self.with_main_window(cx, |main, window, cx| {
                    main.agent_panel.update(cx, |panel, cx| panel.open_project_dialog(None, window, cx));
                }),
            },
            Target::ChangeTheme => {
                self.settings.update(cx, |settings, cx| settings.show_appearance(cx));
                self.open_settings(&OpenSettings, window, cx);
            }
            Target::Thread(id) => match self.mode {
                Mode::Agent => self
                    .agent_panel
                    .update(cx, |panel, cx| panel.select_thread(id, window, cx)),
                Mode::Editor => self.with_main_window(cx, move |main, window, cx| {
                    main.agent_panel
                        .update(cx, |panel, cx| panel.select_thread(id, window, cx));
                }),
            },
            Target::Project(path) => match self.mode {
                Mode::Agent => self.agent_panel.update(cx, |panel, cx| {
                    panel.new_thread_in_project(Some(path), window, cx);
                }),
                Mode::Editor => {
                    if self.root.as_ref() != Some(&path) {
                        self.set_root(Some(path), window, cx);
                    }
                }
            },
            Target::Bot(id) => match self.mode {
                Mode::Agent => self
                    .agent_panel
                    .update(cx, |panel, cx| panel.open_bot(&id, window, cx)),
                Mode::Editor => self.with_main_window(cx, move |main, window, cx| {
                    main.agent_panel
                        .update(cx, |panel, cx| panel.open_bot(&id, window, cx));
                }),
            },
            Target::Group(id) => match self.mode {
                Mode::Agent => self
                    .agent_panel
                    .update(cx, |panel, cx| panel.select_thread(id, window, cx)),
                Mode::Editor => self.with_main_window(cx, move |main, window, cx| {
                    main.agent_panel
                        .update(cx, |panel, cx| panel.select_thread(id, window, cx));
                }),
            },
            Target::OpenTerminalMode => {
                self.enter_terminal_mode(window, cx);
            }
            Target::TerminalTab(tab_id) => {
                self.sync_terminal_workspace_context(cx);
                let ok = self
                    .terminal_workspace
                    .update(cx, |tw, cx| tw.activate_tab(&tab_id, window, cx));
                if ok {
                    self.agent_panel
                        .update(cx, |panel, cx| panel.open_terminal_tab(tab_id, cx));
                    self.sync_surfaces(window, cx);
                }
            }
        }
        cx.notify();
    }

    /// ⌘T: a new tab (follows the active tab type: new terminal when on a terminal tab,
    /// new chat tab otherwise, or surfaces launcher in an editor window).
    fn new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_terminal_mode(cx) {
            self.terminal_workspace.update(cx, |tw, cx| {
                tw.create_new_tab(window, cx);
            });
            return;
        }
        match self.mode {
            Mode::Agent => self.agent_panel.update(cx, |panel, cx| panel.new_tab(window, cx)),
            Mode::Editor => self.open_surface(&OpenSurface, window, cx),
        }
    }

    /// Run `f` on the agent panel's tabs, in the main window only.
    fn with_tabs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut AgentPanel, &mut Window, &mut Context<AgentPanel>),
    ) {
        if self.mode == Mode::Agent {
            self.agent_panel.update(cx, |panel, cx| f(panel, window, cx));
        }
    }

    fn new_thread(&mut self, _: &NewThread, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_terminal_mode(cx) {
            self.terminal_workspace
                .update(cx, |tw, cx| tw.create_page(None, None, window, cx));
            cx.notify();
            return;
        }
        match self.mode {
            Mode::Agent => self
                .agent_panel
                .update(cx, |panel, cx| panel.new_thread(window, cx)),
            Mode::Editor => self.with_main_window(cx, |main, window, cx| {
                main.agent_panel
                    .update(cx, |panel, cx| panel.new_thread(window, cx));
            }),
        }
        cx.notify();
    }

    /// An empty stretch of title bar that drags the window.
    fn drag_region(id: &'static str) -> impl IntoElement {
        div()
            .id(id)
            .flex_1()
            .h_full()
            // Windows moves the window itself, and maximizes it on a double
            // click, from wherever the window says its caption is; it keeps
            // a strip to hold however many tabs crowd the bar.
            .when(cfg!(target_os = "windows"), |this| {
                this.min_w(px(32.)).window_control_area(WindowControlArea::Drag)
            })
            .on_mouse_down(MouseButton::Left, |event, window, _| {
                if event.click_count == 2 {
                    if cfg!(target_os = "linux") {
                        window.zoom_window();
                    } else {
                        window.titlebar_double_click();
                    }
                } else {
                    window.start_window_move();
                }
            })
    }

    /// Close, minimize and maximize, where macOS puts its traffic lights:
    /// Linux and Windows leave them to a window that draws its own title bar.
    fn render_window_buttons(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let active = window.is_window_active();
        let supported = window.window_controls();
        let windows = cfg!(target_os = "windows");
        let button = |id: &'static str, color: u32, area: WindowControlArea| {
            div()
                .id(id)
                .size(px(12.))
                .flex_none()
                .rounded_full()
                .cursor_pointer()
                .bg(if active { rgb(color).into() } else { theme.border })
                .hover(|this| this.opacity(0.75))
                // A press here is for the button, not a drag of the window.
                .occlude()
                // Windows presses these itself once told which is which.
                .when(windows, |this| this.window_control_area(area))
                .when(!windows, |this| {
                    this.on_click(move |_, window, _| match area {
                        WindowControlArea::Close => window.remove_window(),
                        WindowControlArea::Min => window.minimize_window(),
                        _ => window.zoom_window(),
                    })
                })
        };
        div()
            .id("window-buttons")
            .absolute()
            .top_0()
            .left_0()
            .h(layout::HEADER)
            .w(px(TRAFFIC_LIGHTS_WIDTH))
            .pt(layout::HEADER_TOP_INSET)
            .pl(px(14.))
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            // The room around the buttons drags the window, under them so
            // that each button answers for itself.
            .child(
                div()
                    .id("window-buttons-drag")
                    .absolute()
                    .inset_0()
                    .when(windows, |this| this.window_control_area(WindowControlArea::Drag))
                    .when(!windows, |this| {
                        this.on_mouse_down(MouseButton::Left, |event, window, _| {
                            if event.click_count == 2 {
                                window.zoom_window();
                            }
                        })
                    }),
            )
            .child(button("window-close", 0xff5f57, WindowControlArea::Close))
            .when(supported.minimize, |this| this.child(button("window-minimize", 0xfebc2e, WindowControlArea::Min)))
            .when(supported.maximize, |this| this.child(button("window-maximize", 0x28c840, WindowControlArea::Max)))
    }

    /// The main window's way into its editor window.
    fn render_editor_button(&self, id: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        chrome_button(id)
            .child(Icon::new(IconName::SquareCode).size(ICON))
            .on_click(cx.listener(|this, _, window, cx| this.open_editor(&OpenEditor, window, cx)))
            .app_tooltip(t("Open Editor Window (⌘E)"))
    }

    fn render_sidebar(&mut self, reserve_window_buttons: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let sidebar_layout = if self.mode == Mode::Agent {
            self.agent_panel.read(cx).sidebar_layout()
        } else {
            SidebarLayout::Bottom
        };
        let show_terminal_sidebar = self.mode == Mode::Agent
            && sidebar_layout != SidebarLayout::List
            && self.agent_panel.read(cx).sidebar_tab() == SidebarTab::Terminal;
        let active_terminal = self.active_terminal_tab(cx);
        let content = if show_terminal_sidebar {
            self.terminal_workspace
                .update(cx, |tw, cx| tw.render_sidebar(active_terminal.as_deref(), cx))
        } else {
            match self.mode {
                Mode::Agent => crate::panel_views::cached(self.sidebar_view.clone()).into_any_element(),
                Mode::Editor => self.file_tree.clone().into_any_element(),
            }
        };
        // Beside the window buttons: the workspace menu, as in Termany. The
        // sidebar, back and forward buttons sit at the left of the tab strip.
        let header: AnyElement = match self.mode {
            Mode::Agent => self.agent_panel.update(cx, |panel, cx| panel.render_workspace_switcher(cx)),
            Mode::Editor => div()
                .flex()
                .items_center()
                .child(
                    chrome_button("hide-sidebar")
                        .child(crate::icons::sidebar().size(ICON))
                        .text_color(theme.muted_foreground)
                        .on_click(cx.listener(|this, _, window, cx| this.toggle_sidebar(&ToggleSidebar, window, cx)))
                        .app_tooltip(t("Hide Sidebar (⌘B)")),
                )
                .into_any_element(),
        };
        let body = div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .child(div().flex_1().w_full().min_h_0().min_w_0().child(content));

        let sidebar = div()
            .size_full().min_w_0().flex().flex_col().bg(theme.sidebar)
            .child(
                div()
                    .h(layout::HEADER).flex_none().flex().items_center()
                    .gap(layout::SPACE_1)
                    .pt(layout::HEADER_TOP_INSET)
                    .pl(if reserve_window_buttons { px(TRAFFIC_LIGHTS_WIDTH) } else { layout::SIDEBAR_INSET })
                    .pr(layout::SIDEBAR_INSET)
                    .child(div().flex_1().min_w_0().child(header))
                    .when(self.mode == Mode::Agent, |this| {
                        this.child(
                            chrome_button("sidebar-search")
                                .child(crate::icons::search().size(ICON))
                                .text_color(theme.muted_foreground)
                                .accessibility_label(t("Search"))
                                .on_click(cx.listener(|this, _, window, cx| this.search(&Search, window, cx)))
                                .app_tooltip(t("Search")),
                        )
                    })
                    .when(self.mode == Mode::Editor, |this| this.child(Self::drag_region("sidebar-drag"))),
            );

        if self.mode != Mode::Agent {
            return sidebar.child(body);
        }

        match sidebar_layout {
            SidebarLayout::Bottom => sidebar.child(body).child(self.render_sidebar_footer(cx)),
            SidebarLayout::Left => sidebar.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .child(self.render_sidebar_left_rail(cx))
                    .child(body),
            ),
            SidebarLayout::List => sidebar.child(body).child(self.render_sidebar_list_footer(cx)),
        }
    }

    fn render_service_upgrade_banner(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.mode != Mode::Agent {
            return None;
        }
        let pending = cx
            .try_global::<crate::desktop_core::ServiceUpgradeStatus>()
            .and_then(|s| s.0.clone())?;
        let theme = cx.theme().clone();
        let message = if pending.switching {
            crate::i18n::tf(
                "Switching background service to v{version}…",
                &[("version", pending.target_version.clone())],
            )
        } else {
            crate::i18n::tf(
                "Updated to v{version}. The background service will switch automatically after active tasks finish.",
                &[("version", pending.target_version.clone())],
            )
        };
        Some(
            div()
                .flex_none()
                .px(layout::SPACE_4)
                .py(px(7.))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.45))
                .flex()
                .items_center()
                .justify_between()
                .gap(layout::SPACE_3)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_2)
                        .min_w_0()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(
                            Icon::new(IconName::RefreshCw)
                                .size(ICON)
                                .flex_none()
                                .text_color(theme.primary),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(message),
                        ),
                )
                .when(!pending.switching, |this| {
                    this.child(
                        gpui_kit::component::Sizable::xsmall(
                            Button::new("restart-service-now")
                                .outline()
                                .app_label(t("Restart Now"))
                                .on_click(|_, _, cx| crate::hub_view::restart_service_now(cx)),
                        )
                    )
                })
                .into_any_element(),
        )
    }

    fn render_update_button(&self, version: String, rounded: Pixels, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let size = crate::style::size::icon_pixels(cx);
        let badge = size + px(5.);
        let icon_size = size * 0.72;
        let fg = theme.foreground;
        let bg = theme.background;
        chrome_button("install-update")
            .rounded(rounded)
            .accessibility_label(crate::i18n::tf("Update to v{version}", &[("version", version.clone())]))
            .child(
                div()
                    .relative()
                    .size(layout::CONTROL)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .absolute()
                            .rounded_full()
                            .with_animation(
                                "install-update-pulse",
                                Animation::new(std::time::Duration::from_millis(2200)).repeat(),
                                move |ring, delta| {
                                    let t = (delta / 0.65).min(1.0);
                                    let ease = 1.0 - (1.0 - t).powi(2);
                                    let ring_size = badge + px(6. * ease);
                                    ring.size(ring_size).bg(fg.opacity((1.0 - ease) * 0.30))
                                },
                            ),
                    )
                    .child(
                        div()
                            .relative()
                            .size(badge)
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(fg)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(Icon::new(IconName::Download).size(icon_size).text_color(bg))
                                    .with_animation(
                                        "install-update-nudge",
                                        Animation::new(std::time::Duration::from_millis(2200)).repeat(),
                                        |el, delta| {
                                            let nudge = if delta < 0.45 {
                                                ((delta / 0.45) * std::f32::consts::PI).sin() * 1.4
                                            } else {
                                                0.0
                                            };
                                            el.mt(px(nudge))
                                        },
                                    ),
                            ),
                    ),
            )
            .on_click(|_, _, cx| crate::updater::check(cx))
            .app_tooltip(crate::i18n::tf("Update to v{version}", &[("version", version)]))
    }

    fn select_sidebar_tab(&mut self, target: SidebarTab, _window: &mut Window, cx: &mut Context<Self>) {
        if target == SidebarTab::Terminal {
            self.sync_terminal_workspace_context(cx);
        }
        self.agent_panel.update(cx, |panel, cx| panel.set_sidebar_tab(target, cx));
        cx.notify();
    }

    /// Vertical icon rail on the left edge of the sidebar (`SidebarLayout::Left`).
    fn render_sidebar_left_rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let panel = self.agent_panel.read(cx);
        let current = panel.sidebar_tab();
        let show_projects = panel.is_sidebar_tab_visible(SidebarTab::Projects);
        let show_bots = panel.is_sidebar_tab_visible(SidebarTab::Bots);
        let show_terminal = panel.is_sidebar_tab_visible(SidebarTab::Terminal);
        let show_usage = panel.sidebar_usage();
        let projects_badge = panel.sidebar_tab_badge(SidebarTab::Projects);
        let bots_badge = panel.sidebar_tab_badge(SidebarTab::Bots);
        let terminal_badge = (self.terminal_workspace.read(cx).has_running_terminals(), false);
        let update = cx
            .try_global::<crate::updater::AvailableUpdate>()
            .and_then(|update| update.0.clone())
            .filter(|_| self.mode == Mode::Agent);

        let rail_tab = |id: &'static str, title: &'static str, icon: Icon, target: SidebarTab, (running, unread): (bool, bool)| {
            let selected = current == target;
            let icon_el = div()
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .child(icon.size(ICON))
                .when(!selected && (running || unread), |this| {
                    this.child(
                        div()
                            .absolute()
                            .top(px(-3.))
                            .right(px(-4.))
                            .size(px(6.))
                            .rounded_full()
                            .bg(if running { theme.success } else { theme.primary }),
                    )
                });
            chrome_button(id)
                .w(px(34.))
                .h(px(34.))
                .rounded(px(10.))
                .child(icon_el)
                .text_color(theme.muted_foreground)
                .when(selected, |button| {
                    button
                        .custom(ButtonCustomVariant::new(cx).active(theme.list_active))
                        .border_1()
                        .border_color(theme.border)
                        .text_color(theme.foreground)
                })
                .selected(selected)
                .toggled(selected)
                .accessibility_label(t(title))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_sidebar_tab(target, window, cx);
                }))
                .app_tooltip(t(title))
        };

        div()
            .w(LEFT_RAIL_WIDTH)
            .flex_none()
            .h_full()
            .pt(layout::SPACE_3)
            .pb(layout::SPACE_3)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .flex()
            .flex_col()
            .items_center()
            .gap(layout::SPACE_2)
            .when(show_projects, |this| {
                this.child(rail_tab("sidebar-projects", "Projects", Icon::new(IconName::FolderCode), SidebarTab::Projects, projects_badge))
            })
            .when(show_bots, |this| {
                this.child(rail_tab("sidebar-bots", "Bots", crate::icons::bot(), SidebarTab::Bots, bots_badge))
            })
            .when(show_terminal, |this| {
                this.child(rail_tab("sidebar-terminal", "Terminal", crate::icons::terminal(), SidebarTab::Terminal, terminal_badge))
            })
            .child(div().flex_1())
            .child(div().w(px(20.)).h(px(1.)).bg(theme.sidebar_border))
            .when_some(update, |this, version| {
                this.child(self.render_update_button(version, px(10.), cx))
            })
            .when(show_usage, |this| {
                this.child(
                    chrome_button("open-usage")
                        .w(px(34.))
                        .h(px(34.))
                        .rounded(px(10.))
                        .text_color(theme.muted_foreground)
                        .app_icon(IconName::ChartArea)
                        .accessibility_label(t("Usage"))
                        .on_click(cx.listener(|this, _, window, cx| this.open_usage(&OpenUsage, window, cx)))
                        .app_tooltip(t("Usage (⇧⌘U)")),
                )
            })
            .child(
                chrome_button("open-settings")
                    .w(px(34.))
                    .h(px(34.))
                    .rounded(px(10.))
                    .text_color(theme.muted_foreground)
                    .app_icon(IconName::Settings)
                    .accessibility_label(t("Settings"))
                    .on_click(cx.listener(|this, _, window, cx| this.open_settings(&OpenSettings, window, cx)))
                    .app_tooltip(t("Settings (⌘,)")),
            )
    }

    /// Minimal footer for the tabbar-free unified List layout: Settings, optional Usage, and update badge.
    fn render_sidebar_list_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let show_usage = self.agent_panel.read(cx).sidebar_usage();
        let update = cx
            .try_global::<crate::updater::AvailableUpdate>()
            .and_then(|update| update.0.clone())
            .filter(|_| self.mode == Mode::Agent);

        div()
            .flex_none()
            .px(layout::SIDEBAR_INSET)
            .py(layout::SPACE_2)
            .border_t_1()
            .border_color(theme.sidebar_border)
            .flex()
            .items_center()
            .gap(layout::SPACE_1)
            .child(
                div()
                    .id("open-settings")
                    .flex_1()
                    .min_w_0()
                    .h(layout::SIDEBAR_NAV_ROW)
                    .px(layout::SIDEBAR_ROW_INSET)
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .rounded(layout::RADIUS)
                    .cursor_pointer()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .hover(|this| this.bg(theme.list_hover).text_color(theme.foreground))
                    .child(Icon::new(IconName::Settings).size(ICON).flex_none())
                    .child(t("Settings"))
                    .on_click(cx.listener(|this, _, window, cx| this.open_settings(&OpenSettings, window, cx))),
            )
            .when(show_usage, |this| {
                this.child(
                    chrome_button("open-usage")
                        .rounded(layout::RADIUS)
                        .text_color(theme.muted_foreground)
                        .app_icon(IconName::ChartArea)
                        .accessibility_label(t("Usage"))
                        .on_click(cx.listener(|this, _, window, cx| this.open_usage(&OpenUsage, window, cx)))
                        .app_tooltip(t("Usage (⇧⌘U)")),
                )
            })
            .when_some(update, |this, version| {
                this.child(self.render_update_button(version, layout::RADIUS, cx))
            })
    }

    /// Bottom pill navigation in the Agent sidebar: Projects / Bots / Terminal
    /// on the left, Settings (and the optional app update) on the right.
    fn render_sidebar_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let panel = self.agent_panel.read(cx);
        let current = panel.sidebar_tab();
        let show_projects = panel.is_sidebar_tab_visible(SidebarTab::Projects);
        let show_bots = panel.is_sidebar_tab_visible(SidebarTab::Bots);
        let show_terminal = panel.is_sidebar_tab_visible(SidebarTab::Terminal);
        let show_usage = panel.sidebar_usage();
        let visible_tab_count = usize::from(show_projects)
            + usize::from(show_bots)
            + usize::from(show_terminal);
        let projects_badge = panel.sidebar_tab_badge(SidebarTab::Projects);
        let bots_badge = panel.sidebar_tab_badge(SidebarTab::Bots);
        let terminal_badge = (self.terminal_workspace.read(cx).has_running_terminals(), false);
        let update = cx
            .try_global::<crate::updater::AvailableUpdate>()
            .and_then(|update| update.0.clone())
            .filter(|_| self.mode == Mode::Agent);

        let pill = || {
            div()
                .flex()
                .items_center()
                .gap(px(2.))
                .p_1()
                .rounded_full()
                .border_1()
                .border_color(theme.sidebar_border)
                .bg(theme.foreground.opacity(0.035))
        };

        let tab = |id: &'static str, title: &'static str, icon: Icon, target: SidebarTab, (running, unread): (bool, bool)| {
            let selected = current == target;
            let icon_el = div()
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .child(icon.size(ICON))
                .when(!selected && (running || unread), |this| {
                    this.child(
                        div()
                            .absolute()
                            .top(px(-2.))
                            .right(px(-4.))
                            .size(px(6.))
                            .rounded_full()
                            .bg(if running { theme.success } else { theme.primary }),
                    )
                });
            div().flex_1().min_w_0().child(
                chrome_button(id)
                    .w_full()
                    .rounded(layout::CONTROL)
                    .child(icon_el)
                    .text_color(theme.muted_foreground)
                    .when(selected, |button| {
                        button
                            .custom(ButtonCustomVariant::new(cx).active(theme.list_active))
                            .border_1()
                            .border_color(theme.border)
                            .text_color(theme.foreground)
                    })
                    .selected(selected)
                    .toggled(selected)
                    .accessibility_label(t(title))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_sidebar_tab(target, window, cx);
                    }))
                    .app_tooltip(t(title)),
            )
        };

        div()
            .h(px(60.))
            .flex_none()
            .px(layout::SPACE_3)
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .when(visible_tab_count >= 2, |this| {
                this.child(
                    pill()
                        .flex_1()
                        .min_w_0()
                        .when(show_projects, |this| {
                            this.child(tab("sidebar-projects", "Projects", Icon::new(IconName::FolderCode), SidebarTab::Projects, projects_badge))
                        })
                        .when(show_bots, |this| {
                            this.child(tab("sidebar-bots", "Bots", crate::icons::bot(), SidebarTab::Bots, bots_badge))
                        })
                        .when(show_terminal, |this| {
                            this.child(tab("sidebar-terminal", "Terminal", crate::icons::terminal(), SidebarTab::Terminal, terminal_badge))
                        }),
                )
            })
            .when(visible_tab_count < 2, |this| this.child(div().flex_1()))
            .child(
                pill()
                    .flex_none()
                    .when(show_usage, |this| {
                        this.child(
                            chrome_button("open-usage")
                                .rounded(layout::CONTROL)
                                .text_color(theme.muted_foreground)
                                .app_icon(IconName::ChartArea)
                                .accessibility_label(t("Usage"))
                                .on_click(cx.listener(|this, _, window, cx| this.open_usage(&OpenUsage, window, cx)))
                                .app_tooltip(t("Usage (⇧⌘U)")),
                        )
                    })
                    .child(
                        chrome_button("open-settings")
                            .rounded(layout::CONTROL)
                            .text_color(theme.muted_foreground)
                            .app_icon(IconName::Settings)
                            .accessibility_label(t("Settings"))
                            .on_click(cx.listener(|this, _, window, cx| this.open_settings(&OpenSettings, window, cx)))
                            .app_tooltip(t("Settings (⌘,)")),
                    )
                    .when_some(update, |this, version| {
                        this.child(self.render_update_button(version, layout::CONTROL, cx))
                    }),
            )
    }

    /// The agent window's tabs, one per open thread, drawn like a browser's:
    /// the active tab takes the page's color and flows into it, with curved
    /// feet; the others sit on the darker strip, split by thin rules.
    /// Type a new title for a tab's thread or terminal, in the tab itself.
    fn start_tab_rename(&mut self, target: RenamingTab, title: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(title, window, cx);
            input
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        // Enter or leaving the field keeps the title.
        self._rename_subscription = Some(cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.finish_tab_rename(true, cx);
            }
        }));
        self.renaming_tab = Some((target, input));
        cx.notify();
    }

    fn finish_tab_rename(&mut self, keep: bool, cx: &mut Context<Self>) {
        let Some((target, input)) = self.renaming_tab.take() else { return };
        self._rename_subscription = None;
        if keep {
            let title = input.read(cx).value().to_string();
            match target {
                RenamingTab::Thread(id) => {
                    self.agent_panel.update(cx, |panel, cx| panel.rename_thread(id, &title, cx));
                }
                RenamingTab::Terminal(tab_id) => {
                    self.terminal_workspace
                        .update(cx, |tw, cx| tw.rename_tab_by_id(&tab_id, &title, cx));
                }
            }
        }
        cx.notify();
    }

    fn render_chat_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        const RADIUS: Pixels = px(8.);
        const RULE_HEIGHT: Pixels = px(14.);
        const TAB_MAX_WIDTH: Pixels = px(220.);
        const TAB_MIN_WIDTH: Pixels = px(120.);
        let theme = cx.theme().clone();
        let (tabs, active) = self.agent_panel.read(cx).tab_items();
        let count = tabs.len();
        if count > 0 {
            let key = (count, active);
            if self.last_chat_tab.get() != Some(key) {
                self.last_chat_tab.set(Some(key));
                if active == 0 {
                    self.chat_tabs_scroll.set_offset(point(px(0.), px(0.)));
                } else {
                    self.chat_tabs_scroll.scroll_to_item(active);
                }
            }
        }
        let closable = count > 1 || self.agent_panel.read(cx).has_open_thread();
        let icon_size = crate::style::size::icon_pixels(cx);
        // Paint only the curve so the strip or adjacent hover shows through.
        let foot = |left: bool| {
            let background = theme.background;
            div()
                .absolute()
                .bottom_0()
                .size(RADIUS)
                .child(
                    canvas(|_, _, _| (), move |bounds, (), window, _| {
                        let bottom_right = bounds.bottom_right();
                        let (outer_x, inner_x) = if left {
                            (bounds.origin.x, bottom_right.x)
                        } else {
                            (bottom_right.x, bounds.origin.x)
                        };
                        let mut path = PathBuilder::fill();
                        path.move_to(point(outer_x, bottom_right.y));
                        path.arc_to(point(RADIUS, RADIUS), px(0.), false, !left, point(inner_x, bounds.origin.y));
                        path.line_to(point(inner_x, bottom_right.y));
                        path.close();
                        if let Ok(path) = path.build() {
                            window.paint_path(path, background);
                        }
                    })
                    .size_full(),
                )
        };
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .flex()
            .items_end()
            // Leave a gap between the sidebar divider and the active tab's foot.
            .pl(layout::SPACE_2)
            .child(
                div()
                    .id("chat-tabs")
                    .min_w_0()
                    .h_full()
                    .px(RADIUS)
                    .flex()
                    .items_end()
                    .overflow_x_scroll()
                    .track_scroll(&self.chat_tabs_scroll)
                    .children(tabs.into_iter().enumerate().map(|(ix, tab)| {
                let selected = ix == active;
                // Rules split two inactive tabs; none touches the active one.
                let rule = ix + 1 < count && !selected && ix + 1 != active;
                let avatar_size = px(22.);
                let chat_avatar = |avatar: AnyElement| {
                    div()
                        .relative()
                        .child(avatar)
                        .when(tab.running, |face| face.child(
                            div().absolute().bottom_0().right_0().size(px(7.)).rounded_full().bg(theme.primary)
                        ))
                        .into_any_element()
                };
                let terminal_summary = tab
                    .terminal_id
                    .as_deref()
                    .and_then(|tid| self.terminal_workspace.read(cx).tab_summary(tid));
                let display_title = match &terminal_summary {
                    Some(summary) => summary.title.to_string(),
                    None if tab.terminal_id.is_some() => t("Terminal").into(),
                    None => tab.title.clone(),
                };
                let rename_seed = match &terminal_summary {
                    Some(summary) => summary.rename_seed.clone(),
                    None => display_title.clone(),
                };
                let terminal_dup_info = terminal_summary
                    .as_ref()
                    .map(|s| (s.page_id.clone(), s.tab_id.clone()));
                let icon = match &tab.icon {
                    ChatTabIcon::Bot { id, avatar } => chat_avatar(crate::bots::avatar(avatar, id, avatar_size, cx).into_any_element()),
                    ChatTabIcon::Group(id) => chat_avatar(self.agent_panel.read(cx).render_group_avatar(*id, avatar_size, cx)),
                    ChatTabIcon::Agent(_) if tab.running => Icon::new(IconName::LoaderCircle)
                        .size(ICON)
                        .text_color(theme.primary)
                        .with_animation(
                            ("chat-tab-spin", ix),
                            Animation::new(std::time::Duration::from_secs(1)).repeat(),
                            |icon, delta| icon.transform(Transformation::rotate(percentage(delta))),
                        )
                        .into_any_element(),
                    ChatTabIcon::Agent(agent) => crate::agent_icons::agent_icon(agent, icon_size, cx),
                    ChatTabIcon::New => Icon::new(IconName::MessageCirclePlus).size(TAB_ACTION_ICON).into_any_element(),
                    ChatTabIcon::Terminal(tid) => {
                        self.terminal_workspace.read(cx).render_tab_icon_for(tid, selected, cx)
                    }
                };
                let edit_label = match &tab.icon {
                    ChatTabIcon::Bot { .. } => t("Edit bot…"),
                    ChatTabIcon::Group(_) => t("Edit group chat…"),
                    _ => t("Rename"),
                };
                let tab_editable = (tab.id.is_some()
                    && !matches!(&tab.icon, ChatTabIcon::Bot { id, .. } if self.agent_panel.read(cx).is_cloud_bot(id)))
                    || tab.terminal_id.is_some();
                let is_renaming_this = match (&self.renaming_tab, tab.id, tab.terminal_id.as_deref()) {
                    (Some((RenamingTab::Thread(rid), _)), Some(id), _) => *rid == id,
                    (Some((RenamingTab::Terminal(rtid), _)), _, Some(tid)) => rtid.as_str() == tid,
                    _ => false,
                };
                let edit_tab = {
                    let id = tab.id;
                    let tid = tab.terminal_id.clone();
                    let title = rename_seed;
                    let icon = tab.icon;
                    move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| match &icon {
                        ChatTabIcon::Bot { id, .. } => {
                            if !this.agent_panel.read(cx).is_cloud_bot(id) {
                                this.agent_panel.update(cx, |panel, cx| panel.open_bot_dialog(Some(id.clone()), window, cx));
                            }
                        }
                        ChatTabIcon::Group(id) => {
                            this.agent_panel.update(cx, |panel, cx| panel.open_group_dialog(Some(*id), window, cx));
                        }
                        ChatTabIcon::Terminal(_) => {
                            if let Some(tid) = tid.clone() {
                                this.start_tab_rename(RenamingTab::Terminal(tid), title.clone(), window, cx);
                            }
                        }
                        _ => {
                            if let Some(id) = id {
                                this.start_tab_rename(RenamingTab::Thread(id), title.clone(), window, cx);
                            }
                        }
                    }
                };
                let drop_terminal_id = tab.terminal_id.clone();
                div()
                    .id(("chat-tab", ix))
                    .group("chat-tab")
                    .relative()
                    // Full width until crowded, shrink down to a readable minimum, then scroll horizontally.
                    .w(TAB_MAX_WIDTH)
                    .flex_shrink(1.)
                    .min_w(TAB_MIN_WIDTH)
                    .h_full()
                    .pl_3()
                    .pr_1p5()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_t(RADIUS)
                    .text_size(TEXT)
                    .cursor_pointer()
                    .map(|this| {
                        if selected {
                            this.bg(theme.background)
                                .text_color(theme.foreground)
                                .when(ix == 0, |this| this.child(foot(true).left(-RADIUS)))
                                .when(ix + 1 == count, |this| this.child(foot(false).right(-RADIUS)))
                        } else {
                            // Draw shared corners over the inactive tab's hover fill.
                            this.text_color(theme.muted_foreground)
                                .hover(|this| this.bg(theme.list_hover).text_color(theme.foreground))
                                .when(ix + 1 == active, |this| this.child(foot(true).right_0()))
                                .when(ix == active + 1, |this| this.child(foot(false).left_0()))
                        }
                    })
                    .when_some(drop_terminal_id, |this, target_tid| {
                        this.drag_over::<DraggedPane>(|style, _, _, cx| {
                            let theme = cx.theme();
                            style.bg(theme.primary.opacity(0.14))
                        })
                        .on_drop(cx.listener(move |this, drag: &DraggedPane, window, cx| {
                            this.terminal_workspace.update(cx, |tw, cx| {
                                tw.move_pane_to_tab_by_id(drag, &target_tid, window, cx);
                            });
                        }))
                    })
                    .child(div().flex_none().flex().items_center().child(icon))
                    .child(if is_renaming_this {
                        if let Some((_, input)) = &self.renaming_tab {
                            div()
                                .flex_1()
                                .min_w_0()
                                // Clicks in the field stay there: the tab would
                                // otherwise take them and move focus away.
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                // Esc puts the old title back.
                                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                                    if event.keystroke.key == "escape" {
                                        cx.stop_propagation();
                                        this.finish_tab_rename(false, cx);
                                    }
                                }))
                                .child(gpui_kit::component::Sizable::small(Input::new(input).text_size(TEXT)))
                                .into_any_element()
                        } else {
                            div().flex_1().into_any_element()
                        }
                    } else {
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(display_title)
                            .into_any_element()
                    })
                    .when(closable, |this| {
                        this.child(
                            div()
                                .id(("chat-tab-close", ix))
                                .size(px(18.))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .text_color(theme.muted_foreground)
                                .hover(|this| this.bg(theme.foreground.opacity(0.1)).text_color(theme.foreground))
                                .child(Icon::new(IconName::X).size(TAB_ACTION_ICON))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.agent_panel.update(cx, |panel, cx| panel.close_tab(Some(ix), window, cx));
                                })),
                        )
                    })
                    .when(rule, |this| {
                        this.child(
                            div()
                                .absolute()
                                .right_0()
                                .top((layout::HEADER - layout::HEADER_TOP_INSET - RULE_HEIGHT) / 2.)
                                .h(RULE_HEIGHT)
                                .w(px(1.))
                                .bg(theme.border)
                                .group_hover("chat-tab", |this| this.invisible()),
                        )
                    })
                    .on_mouse_down(MouseButton::Middle, cx.listener(move |this, _, window, cx| {
                        this.agent_panel.update(cx, |panel, cx| panel.close_tab(Some(ix), window, cx));
                    }))
                    .on_click(cx.listener({
                        let edit_tab = edit_tab.clone();
                        move |this, event: &ClickEvent, window, cx| {
                            this.agent_panel.update(cx, |panel, cx| panel.select_tab(ix, window, cx));
                            if event.click_count() == 2 {
                                edit_tab(this, window, cx);
                            }
                        }
                    }))
                    .context_menu({
                        let workspace = cx.entity().downgrade();
                        let editable = tab_editable;
                        move |menu, window, cx| {
                            let menu_id = workspace
                                .update(cx, |this, cx| this.open_chat_tab_menu(window, cx))
                                .ok();
                            if let Some(menu_id) = menu_id {
                                let menu_entity = cx.entity();
                                let workspace_dismiss = workspace.clone();
                                cx.subscribe_in(&menu_entity, window, move |_, _, _: &DismissEvent, window, cx| {
                                    let _ = workspace_dismiss
                                        .update(cx, |this, cx| this.close_chat_tab_menu(menu_id, window, cx));
                                })
                                .detach();
                            }
                            let (rename, dup_ws, close, reopen) = (
                                workspace.clone(),
                                workspace.clone(),
                                workspace.clone(),
                                workspace.clone(),
                            );
                            let edit_tab = edit_tab.clone();
                            let dup_info = terminal_dup_info.clone();
                            menu.when(editable, |menu| {
                                menu.item(crate::style::menu_item(edit_label).on_click(move |_, window, cx| {
                                    rename.update(cx, |this, cx| edit_tab(this, window, cx)).ok();
                                }))
                                .when_some(dup_info, |menu, (pid, tid)| {
                                    menu.item(crate::style::menu_item(t("Duplicate")).on_click(move |_, window, cx| {
                                        dup_ws
                                            .update(cx, |this, cx| {
                                                this.terminal_workspace
                                                    .update(cx, |tw, cx| tw.duplicate_tab_by_id(&pid, &tid, window, cx));
                                            })
                                            .ok();
                                    }))
                                })
                                .separator()
                            })
                            .item(crate::style::menu_item(t("Close Tab")).on_click(move |_, window, cx| {
                                close
                                    .update(cx, |this, cx| {
                                        this.agent_panel.update(cx, |panel, cx| panel.close_tab(Some(ix), window, cx))
                                    })
                                    .ok();
                            }))
                            .separator()
                            .item(crate::style::menu_item(t("Reopen Closed Tab")).on_click(move |_, window, cx| {
                                reopen
                                    .update(cx, |this, cx| {
                                        let tw = this.terminal_workspace.clone();
                                        this.agent_panel.update(cx, |panel, cx| {
                                            panel.reopen_tab_with(|tid, cx| tw.read(cx).has_tab(tid), window, cx);
                                        });
                                    })
                                    .ok();
                            }))
                        }
                    })
            })),
            )
            .child(
                div()
                    .id("new-chat-tab-drop")
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .pl_1()
                    .rounded(RADIUS)
                    .drag_over::<DraggedPane>(|style, _, _, cx| {
                        let theme = cx.theme();
                        style.bg(theme.primary.opacity(0.14))
                    })
                    .on_drop(cx.listener(|this, drag: &DraggedPane, window, cx| {
                        this.terminal_workspace
                            .update(cx, |tw, cx| tw.move_pane_to_new_tab(drag, window, cx));
                    }))
                    .child(
                        chrome_button("new-chat-tab")
                            .text_color(theme.muted_foreground)
                            .child(Icon::new(IconName::Plus).size(TAB_ACTION_ICON))
                            .on_click(cx.listener(|this, _, window, cx| this.new_tab(&NewTab, window, cx)))
                            .app_tooltip(t("New Tab (⌘T)")),
                    ),
            )
            // The strip past the tabs drags the window.
            .child(Self::drag_region("chat-tabs-drag"))
    }

    fn open_chat_tab_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> usize {
        self.chat_tab_menu_id = self.chat_tab_menu_id.wrapping_add(1);
        self.chat_tab_menu_open = true;
        self.sync_surface_overlay(window, cx);
        self.chat_tab_menu_id
    }

    fn close_chat_tab_menu(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.chat_tab_menu_id == id {
            self.chat_tab_menu_open = false;
            self.sync_surface_overlay(window, cx);
        }
    }

    fn sync_surface_overlay(&self, window: &mut Window, cx: &mut Context<Self>) {
        let expanded = self.surfaces.read(cx).is_expanded();
        let agent_visible = !expanded && !self.is_terminal_mode(cx) && self.mode == Mode::Agent;
        let covered = (!expanded && (self.overview_open || self.chat_tab_menu_open))
            || (agent_visible && self.agent_panel.read(cx).has_webview_overlay(cx));
        self.surfaces
            .update(cx, |surfaces, cx| surfaces.set_overlay_covered(covered, window, cx));
    }

    fn set_overview_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.overview_open = open;
        if !open {
            self.overview_model_picker = false;
            self.overview_access_picker = false;
            self.agent_panel.update(cx, |panel, _| panel.close_overview_picker());
        }
        self.overview_git = None;
        let poll_project = open && !self.active_bot_chat;
        self.overview_poll = poll_project.then(|| cx.spawn(async move |this, cx| {
            loop {
                let Ok((machine, dir)) = this.read_with(cx, |this, _| this.conversation_location()) else {
                    break;
                };
                if let Some(dir) = dir {
                    let target = (machine, dir);
                    let (machine, dir) = target.clone();
                    let snapshot = cx.background_executor()
                        .spawn(async move { git::snapshot(machine.as_deref(), &dir) })
                        .await;
                    if this.update(cx, |this, cx| {
                        let location = this.conversation_location();
                        if location.0 == target.0 && location.1.as_ref() == Some(&target.1) {
                            let result = Some((target, snapshot));
                            if this.overview_git != result {
                                this.overview_git = result;
                                cx.notify();
                            }
                        }
                    }).is_err() {
                        break;
                    }
                }
                cx.background_executor().timer(POLL_INTERVAL).await;
            }
        }));
        cx.notify();
    }

    fn render_project_overview(&self, cx: &Context<Self>) -> impl IntoElement {
        let workspace = cx.entity().downgrade();
        let theme = cx.theme();
        Popover::new("project-overview")
            .anchor(Anchor::TopRight)
            .open(self.overview_open)
            .on_open_change(cx.listener(|this, open: &bool, _, cx| this.set_overview_open(*open, cx)))
            .p_0()
            .trigger(
                chrome_button("project-overview-button")
                    .child(Icon::new(IconName::SquareMenu).size(ICON))
                    .text_color(if self.overview_open { theme.primary } else { theme.muted_foreground })
                    .accessibility_label(t("Project Overview")),
            )
            .content(move |_, _, cx| {
                workspace
                    .read_with(cx, |this, cx| {
                        if this.overview_model_picker {
                            this.agent_panel.read(cx).picker().into_any_element()
                        } else if this.overview_access_picker {
                            this.bot_access_picker_content(workspace.clone(), cx)
                        } else {
                            this.project_overview_content(workspace.clone(), cx)
                        }
                    })
                    .unwrap_or_else(|_| div().into_any_element())
            })
    }

    fn overview_workspace_row(
        workspace: WeakEntity<Self>,
        entry: Option<&crate::threads::Workspace>,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let leading = match entry {
            Some(ws) => crate::workspace_switcher::avatar(
                ws.icon.as_deref(),
                &ws.title,
                crate::style::size::icon_pixels(cx),
                cx,
            ),
            None => Icon::new(IconName::Layers)
                .size(ICON)
                .flex_none()
                .text_color(theme.muted_foreground)
                .into_any_element(),
        };
        let title = entry.map(|ws| ws.title.clone()).unwrap_or_else(crate::remote::this_name);
        let hover = theme.list_hover;
        div()
            .id("overview-workspace")
            .h(layout::CONTROL)
            .px(layout::SPACE_2)
            .rounded(layout::RADIUS)
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .min_w_0()
            .child(leading)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(title),
            )
            .child(Icon::new(IconName::ChevronRight).size(ICON).flex_none().text_color(theme.muted_foreground))
            .cursor_pointer()
            .hover(move |this| this.bg(hover))
            .on_click(move |_, window, cx| {
                let _ = workspace.update(cx, |this, cx| {
                    this.set_overview_open(false, cx);
                    this.settings.update(cx, |settings, cx| settings.show_workspaces(cx));
                    this.open_settings(&OpenSettings, window, cx);
                });
            })
            .into_any_element()
    }

    fn bot_overview_row(
        id: &'static str,
        leading: AnyElement,
        label: AnyElement,
        trailing: Option<IconName>,
        cx: &App,
    ) -> Stateful<Div> {
        let theme = cx.theme();
        div()
            .id(id)
            .h(layout::CONTROL)
            .px(layout::SPACE_2)
            .rounded(layout::RADIUS)
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .min_w_0()
            .child(leading)
            .child(label)
            .when_some(trailing, |this, icon| {
                this.child(Icon::new(icon).size(ICON).flex_none().text_color(theme.muted_foreground))
            })
    }

    fn bot_overview_label(text: String) -> AnyElement {
        div().flex_1().min_w_0().truncate().child(text).into_any_element()
    }

    fn bot_overview_panel() -> Div {
        div().w(px(320.)).p(layout::SPACE_2).flex().flex_col().gap(layout::SPACE_1).text_size(TEXT)
    }

    fn bot_overview_folder_row(
        folder: Option<&Path>,
        can_open: bool,
        workspace: WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let label = folder.map_or_else(|| "workspace".to_string(), crate::threads::project_label);
        Self::bot_overview_row(
            "overview-bot-folder",
            Icon::new(IconName::FolderRoot).size(ICON).flex_none().text_color(theme.muted_foreground).into_any_element(),
            Self::bot_overview_label(label),
            can_open.then_some(IconName::FolderTree),
            cx,
        )
        .when(can_open, |row| {
            row.cursor_pointer().hover(|this| this.bg(theme.list_hover)).on_click(move |_, window, cx| {
                let _ = workspace.update(cx, |this, cx| {
                    this.sync_agent_surface_location(window, cx);
                    this.sync_surfaces(window, cx);
                    if this.surfaces.update(cx, |host, cx| {
                        host.open("files", window, cx) || host.open("terminal", window, cx)
                    }) {
                        this.set_overview_open(false, cx);
                    }
                });
            })
        })
        .into_any_element()
    }

    fn bot_overview_content(
        &self,
        bot: crate::bots::Bot,
        workspace: WeakEntity<Self>,
        cx: &App,
    ) -> AnyElement {
        use crate::agent_panel::BotModelState;
        let theme = cx.theme().clone();
        let icon_px = crate::style::size::icon_pixels(cx);
        let ws = self.agent_panel.read(cx).active_bot_workspace();
        let custom_row = |id, leading, label, trailing| Self::bot_overview_row(id, leading, label, trailing, cx);
        let ellipsis = Self::bot_overview_label;

        if let Some(cloud) = bot.cloud.as_ref() {
            let is_grok = cloud.provider == crate::grok_bot::PROVIDER;
            let bot_row = custom_row(
                "overview-bot",
                crate::bots::avatar(&bot.avatar, &bot.id, px(18.), cx).into_any_element(),
                ellipsis(bot.name.clone()),
                None,
            );
            let runtime_label = if is_grok {
                match bot.model.as_deref().filter(|m| !m.trim().is_empty()) {
                    Some(auth) => format!("Grok Bot · {auth}"),
                    None => "Grok Bot".to_string(),
                }
            } else {
                match bot.model.as_deref().filter(|m| !m.trim().is_empty()) {
                    Some(model) => format!("FastClaw · {model}"),
                    None => t("FastClaw Cloud Agent").to_string(),
                }
            };
            let runtime_icon = if is_grok {
                crate::agent_icons::agent_icon(crate::grok_bot::PROVIDER, icon_px, cx)
            } else {
                Icon::new(IconName::Globe)
                    .size(ICON)
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .into_any_element()
            };
            let runtime_row = custom_row(
                "overview-bot-model",
                runtime_icon,
                ellipsis(runtime_label),
                None,
            );
            let readonly_label = if is_grok {
                t("Managed via Webhook · Read-only")
            } else {
                t("Managed on FastClaw · Read-only")
            };
            let readonly_row = custom_row(
                "overview-bot-readonly",
                Icon::new(IconName::Lock)
                    .size(ICON)
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .into_any_element(),
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(readonly_label)
                    .into_any_element(),
                None,
            );
            let base_url = cloud.base_url.clone();
            let cloud_im_ws = workspace.clone();
            let cloud_im_bot_id = bot.id.clone();
            let cloud_im_row = custom_row(
                "overview-cloud-bot-im",
                Icon::new(IconName::Send).size(ICON).flex_none().text_color(theme.muted_foreground).into_any_element(),
                ellipsis(t("IM Channels").to_string()),
                Some(IconName::ChevronRight),
            )
            .cursor_pointer()
            .hover(|this| this.bg(theme.list_hover))
            .on_click(move |_, window, cx| {
                let _ = cloud_im_ws.update(cx, |this, cx| {
                    this.set_overview_open(false, cx);
                    this.agent_panel.update(cx, |panel, cx| {
                        panel.open_im_channels_for_bot(cloud_im_bot_id.clone(), window, cx);
                    });
                });
            });
            return Self::bot_overview_panel()
                .child(Self::overview_workspace_row(workspace.clone(), ws.as_ref(), cx))
                .child(bot_row)
                .child(runtime_row)
                .child(readonly_row)
                .child(cloud_im_row)
                .when(!base_url.is_empty(), |panel| {
                    panel.child(
                        div()
                            .px(layout::SPACE_2)
                            .pb(layout::SPACE_1)
                            .text_size(rems(0.82))
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(base_url),
                    )
                })
                .into_any_element();
        }

        let bot_workspace = workspace.clone();
        let bot_id_for_edit = bot.id.clone();
        let bot_row = custom_row(
            "overview-bot",
            crate::bots::avatar(&bot.avatar, &bot.id, px(18.), cx).into_any_element(),
            ellipsis(bot.name.clone()),
            Some(IconName::ChevronRight),
        )
        .cursor_pointer()
        .hover(|this| this.bg(theme.list_hover))
        .on_click(move |_, window, cx| {
            let _ = bot_workspace.update(cx, |this, cx| {
                this.set_overview_open(false, cx);
                this.agent_panel
                    .update(cx, |panel, cx| panel.open_bot_dialog(Some(bot_id_for_edit.clone()), window, cx));
            });
        });

        let model_row = match self.agent_panel.read(cx).active_bot_model_state(cx) {
            BotModelState::Detecting => custom_row(
                "overview-bot-model",
                Icon::new(IconName::Bot).size(ICON).flex_none().text_color(theme.muted_foreground).into_any_element(),
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(theme.muted_foreground)
                    .child(t("Detecting agents…"))
                    .into_any_element(),
                None,
            ),
            BotModelState::Failed => custom_row(
                "overview-bot-model",
                Icon::new(IconName::CircleAlert).size(ICON).flex_none().text_color(theme.danger).into_any_element(),
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(theme.danger)
                    .child(t("Agents unavailable"))
                    .into_any_element(),
                None,
            ),
            BotModelState::EnableAgents | BotModelState::InstallLocal | BotModelState::NoneInstalled => {
                let text = match self.agent_panel.read(cx).active_bot_model_state(cx) {
                    BotModelState::EnableAgents => t("Enable an agent first"),
                    BotModelState::InstallLocal => t("Install a local agent first"),
                    _ => t("No agent installed"),
                };
                let settings_workspace = workspace.clone();
                custom_row(
                    "overview-bot-model",
                    Icon::new(IconName::Bot).size(ICON).flex_none().text_color(theme.muted_foreground).into_any_element(),
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_color(theme.muted_foreground)
                        .child(text)
                        .into_any_element(),
                    Some(IconName::ChevronRight),
                )
                .cursor_pointer()
                .hover(|this| this.bg(theme.list_hover))
                .on_click(move |_, window, cx| {
                    let _ = settings_workspace.update(cx, |this, cx| {
                        this.set_overview_open(false, cx);
                        let machine = this.agent_panel.read(cx).workspace_machine();
                        this.settings.update(cx, |settings, cx| settings.show_agents_for(machine, cx));
                        this.open_settings_dialog(window, cx);
                    });
                })
            }
            BotModelState::Ready { agent, label, effort, running } => {
                let picker_workspace = workspace.clone();
                let label_el = div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(label),
                    )
                    .when_some(effort, |this, effort| {
                        this.child(div().flex_none().text_color(theme.muted_foreground).child(effort))
                    })
                    .into_any_element();
                custom_row(
                    "overview-bot-model",
                    crate::agent_icons::agent_icon(&agent, icon_px, cx),
                    label_el,
                    Some(IconName::ChevronRight),
                )
                .when(running, |this| this.opacity(0.5))
                .when(!running, |this| {
                    this.cursor_pointer()
                        .hover(|this| this.bg(theme.list_hover))
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            let _ = picker_workspace.update(cx, |this, cx| {
                                let opened = this
                                    .agent_panel
                                    .update(cx, |panel, cx| panel.open_overview_picker(window, cx));
                                if opened {
                                    this.overview_model_picker = true;
                                    cx.notify();
                                }
                            });
                        })
                })
            }
        };

        let access_value = self
            .agent_panel
            .read(cx)
            .active_bot_access()
            .unwrap_or_else(|| bot.access.clone());
        let access_icon = Self::access_icon(&access_value);
        let access_workspace = workspace.clone();
        let access_row = custom_row(
            "overview-bot-access",
            Icon::new(access_icon)
                .size(ICON)
                .flex_none()
                .text_color(theme.muted_foreground)
                .into_any_element(),
            ellipsis(crate::threads::access_name(&access_value).to_string()),
            Some(IconName::ChevronRight),
        )
        .cursor_pointer()
        .hover(|this| this.bg(theme.list_hover))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            let _ = access_workspace.update(cx, |this, cx| {
                this.overview_model_picker = false;
                this.overview_access_picker = true;
                cx.notify();
            });
        });

        let im_workspace = workspace.clone();
        let im_bot_id = bot.id.clone();
        let im_row = custom_row(
            "overview-bot-im",
            Icon::new(IconName::Send)
                .size(ICON)
                .flex_none()
                .text_color(theme.muted_foreground)
                .into_any_element(),
            ellipsis(t("IM Channels").to_string()),
            Some(IconName::ChevronRight),
        )
        .cursor_pointer()
        .hover(|this| this.bg(theme.list_hover))
        .on_click(move |_, window, cx| {
            let _ = im_workspace.update(cx, |this, cx| {
                this.set_overview_open(false, cx);
                this.agent_panel.update(cx, |panel, cx| {
                    panel.open_im_channels_for_bot(im_bot_id.clone(), window, cx);
                });
            });
        });

        Self::bot_overview_panel()
            .child(Self::overview_workspace_row(workspace.clone(), ws.as_ref(), cx))
            .child(bot_row)
            .child(model_row)
            .child(access_row)
            .child(Self::bot_overview_folder_row(bot.folder.as_deref(), true, workspace.clone(), cx))
            .child(im_row)
            .children(self.overview_tasks(workspace, cx))
            .into_any_element()
    }

    fn group_overview_content(&self, group: GroupOverview, workspace: WeakEntity<Self>, cx: &App) -> AnyElement {
        let panel = self.agent_panel.read(cx);
        let ws = panel.active_workspace();
        let theme = cx.theme();
        let id = group.thread;
        let edit = workspace.clone();
        let group_row = Self::bot_overview_row(
            "overview-group",
            panel.render_group_avatar(id, px(18.), cx),
            Self::bot_overview_label(group.title),
            group.editable.then_some(IconName::ChevronRight),
            cx,
        )
        .when(group.editable, |row| {
            row.cursor_pointer().hover(|this| this.bg(theme.list_hover)).on_click(move |_, window, cx| {
                let _ = edit.update(cx, |this, cx| {
                    this.set_overview_open(false, cx);
                    this.agent_panel.update(cx, |panel, cx| panel.open_group_dialog(Some(id), window, cx));
                });
            })
        });

        let count_key = if !group.member_names.is_empty() && group.member_count > group.member_names.len() {
            "and others ({n} members)"
        } else if group.member_count == 1 {
            "{n} member"
        } else {
            "{n} members"
        };
        let member_count = tf(count_key, &[("n", group.member_count.to_string())]);
        let members = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(layout::SPACE_1)
            .when(!group.member_names.is_empty(), |row| {
                row.child(div().min_w_0().truncate().child(group.member_names.join(t(", "))))
            })
            .child(div().flex_none().text_color(theme.muted_foreground).child(member_count));
        let icon = |name| Icon::new(name).size(ICON).flex_none().text_color(theme.muted_foreground).into_any_element();
        let (access_icon, access_label) = group.shared_access.as_deref().map_or(
            (IconName::Shield, t("Permissions by member")),
            |access| (Self::access_icon(access), crate::threads::access_name(access)),
        );
        let can_open_folder = self.remote.as_ref().map_or(self.work_dir.is_some(), |(_, folder)| folder.is_some());

        Self::bot_overview_panel()
            .child(Self::overview_workspace_row(workspace.clone(), ws.as_deref(), cx))
            .child(group_row)
            .child(Self::bot_overview_row("overview-group-members", icon(IconName::Users), members.into_any_element(), None, cx))
            .child(Self::bot_overview_row("overview-group-access", icon(access_icon), Self::bot_overview_label(access_label.into()), None, cx))
            .child(Self::bot_overview_folder_row(group.folder.as_deref(), can_open_folder, workspace.clone(), cx))
            .child({
                let im_group_ws = workspace.clone();
                Self::bot_overview_row(
                    "overview-group-im",
                    icon(IconName::Send),
                    Self::bot_overview_label(t("IM Channels").to_string()),
                    Some(IconName::ChevronRight),
                    cx,
                )
                .cursor_pointer()
                .hover(|this| this.bg(theme.list_hover))
                .on_click(move |_, window, cx| {
                    let _ = im_group_ws.update(cx, |this, cx| {
                        this.set_overview_open(false, cx);
                        this.agent_panel.update(cx, |panel, cx| {
                            panel.open_im_channels_for_group(id, window, cx);
                        });
                    });
                })
            })
            .children(self.overview_tasks(workspace, cx))
            .into_any_element()
    }

    fn access_icon(access: &str) -> IconName {
        match access {
            "edit" => IconName::FilePen,
            "ask" => IconName::ShieldQuestionMark,
            "read_only" => IconName::Lock,
            _ => IconName::LockOpen,
        }
    }

    fn bot_access_picker_content(&self, workspace: WeakEntity<Self>, cx: &App) -> AnyElement {
        let theme = cx.theme().clone();
        let current = self
            .agent_panel
            .read(cx)
            .active_bot_access()
            .or_else(|| self.agent_panel.read(cx).active_bot().map(|b| b.access))
            .unwrap_or_else(|| "full".into());
        let back_workspace = workspace.clone();
        let header = div()
            .id("overview-access-back")
            .h(layout::CONTROL)
            .px(layout::SPACE_2)
            .rounded(layout::RADIUS)
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .cursor_pointer()
            .hover(|this| this.bg(theme.list_hover))
            .child(Icon::new(IconName::ChevronLeft).size(ICON).flex_none().text_color(theme.muted_foreground))
            .child(div().flex_1().font_weight(FontWeight::MEDIUM).child(t("Permissions")))
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                let _ = back_workspace.update(cx, |this, cx| {
                    this.overview_access_picker = false;
                    cx.notify();
                });
            });

        div()
            .w(px(320.))
            .p(layout::SPACE_2)
            .flex()
            .flex_col()
            .gap(layout::SPACE_1)
            .text_size(TEXT)
            .child(header)
            .children(crate::threads::ACCESS_LEVELS.into_iter().map(|(id, name)| {
                let selected = current == id;
                let ws = workspace.clone();
                div()
                    .id(SharedString::from(format!("overview-access-{id}")))
                    .h(layout::CONTROL)
                    .px(layout::SPACE_2)
                    .rounded(layout::RADIUS)
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .cursor_pointer()
                    .hover(|this| this.bg(theme.list_hover))
                    .child(Icon::new(Self::access_icon(id)).size(ICON).flex_none().text_color(theme.muted_foreground))
                    .child(div().flex_1().child(t(name)))
                    .when(selected, |this| {
                        this.child(Icon::new(IconName::Check).size(ICON).flex_none().text_color(theme.primary))
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = ws.update(cx, |this, cx| {
                            this.agent_panel.update(cx, |panel, cx| panel.set_access(id, cx));
                            this.overview_access_picker = false;
                            this.set_overview_open(false, cx);
                        });
                    })
            }))
            .into_any_element()
    }

    fn project_overview_content(&self, workspace: WeakEntity<Self>, cx: &App) -> AnyElement {
        if let Some(bot) = self.agent_panel.read(cx).active_bot() {
            return self.bot_overview_content(bot, workspace, cx);
        }
        if let Some(group) = self.agent_panel.read(cx).active_group_overview() {
            return self.group_overview_content(group, workspace, cx);
        }
        let theme = cx.theme();
        let (machine, dir) = self.conversation_location();
        let ws = self.agent_panel.read(cx).active_workspace();
        let snapshot = self.overview_git.as_ref()
            .filter(|((id, path), _)| id == &machine && Some(path) == dir.as_ref());
        let project = self.agent_panel.read(cx).conversation_project();
        let project_name = project.as_deref().map(crate::threads::project_label)
            .unwrap_or_else(|| t("No project").into());
        let checkout = match (&dir, &project) {
            (Some(dir), Some(project)) if dir != project => t("Worktree"),
            (_, Some(_)) => t("Current folder"),
            _ => t("No project"),
        };
        let git = snapshot.and_then(|(_, git)| git.as_ref());
        let branch = match git {
            Some(git) => git.branch.as_deref().filter(|branch| *branch != "HEAD")
                .unwrap_or_else(|| t("Detached HEAD")),
            None if dir.is_some() && snapshot.is_none() => t("Loading…"),
            None => t("Terminal"),
        };
        let diff = git.map(|git| format!("{} ({})", t("Diff"), git.statuses.len()))
            .unwrap_or_else(|| t("Diff").into());
        let row = |id, icon, label: String, trailing| {
            div().id(id).h(layout::CONTROL).px(layout::SPACE_2).rounded(layout::RADIUS)
                .flex().items_center().gap(layout::SPACE_2).min_w_0()
                .child(Icon::new(icon).size(ICON).flex_none().text_color(theme.muted_foreground))
                .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(label))
                .child(Icon::new(trailing).size(ICON).flex_none().text_color(theme.muted_foreground))
                .cursor_pointer().hover(|this| this.bg(theme.list_hover))
        };
        let open_surface = |surface| {
            let workspace = workspace.clone();
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let _ = workspace.update(cx, |this, cx| {
                    this.sync_agent_surface_location(window, cx);
                    if this.surfaces.update(cx, |host, cx| host.open(surface, window, cx)) {
                        this.set_overview_open(false, cx);
                    }
                });
            }
        };
        let project_workspace = workspace.clone();
        div().w(px(320.)).p(layout::SPACE_2).flex().flex_col().gap(layout::SPACE_1).text_size(TEXT)
            .child(Self::overview_workspace_row(workspace.clone(), ws.as_deref(), cx))
            .when_some(project, |this, project| this.child(
                row("overview-project", IconName::Folder, project_name, IconName::ExternalLink)
                    .aria_label(t("Open in Editor"))
                    .on_click(move |_, window, cx| {
                        let _ = project_workspace.update(cx, |this, cx| {
                            this.set_overview_open(false, cx);
                            this.open_editor_window(machine.clone(), Some(project.clone()), window, cx);
                        });
                    }),
            ))
            .when(dir.is_some(), |this| this.child(
                row("overview-worktree", IconName::GitFork, checkout.into(), IconName::FolderTree)
                    .on_click(open_surface("files")),
            ))
            .child(
                row("overview-branch", IconName::GitBranch, branch.into(), IconName::SquareTerminal)
                    .on_click(open_surface("terminal")),
            )
            .when(git.is_some(), |this| this.child(
                row("overview-diff", IconName::FileDiff, diff, IconName::ChevronRight)
                    .on_click(open_surface("diff")),
            ))
            .children(self.overview_context(cx))
            .children(self.overview_tasks(workspace, cx))
            .into_any_element()
    }

    /// How much context the open thread sends its agent with each message;
    /// amber once the window is nearly full.
    fn overview_context(&self, cx: &App) -> Option<AnyElement> {
        use crate::threads::format_tokens;
        let theme = cx.theme();
        let context = self.agent_panel.read(cx).thread_context()?;
        let used = format_tokens(context.tokens);
        let (label, nearly_full) = match context.window.filter(|w| *w > 0) {
            Some(window) => (
                tf("Context {used} / {window}", &[("used", used), ("window", format_tokens(window))]),
                context.tokens.saturating_mul(10) >= window.saturating_mul(8),
            ),
            None => (tf("Context {used}", &[("used", used)]), false),
        };
        Some(
            div().h(layout::CONTROL).px(layout::SPACE_2)
                .flex().items_center().gap(layout::SPACE_2).min_w_0()
                .child(Icon::new(IconName::ChartPie).size(ICON).flex_none().text_color(theme.muted_foreground))
                .child(
                    div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap()
                        .when(nearly_full, |this| this.text_color(theme.warning))
                        .child(label),
                )
                .into_any_element(),
        )
    }

    /// The open thread's scheduled tasks: the ones that continue it, and
    /// the one that started it. Nothing when it has none.
    fn overview_tasks(&self, workspace: WeakEntity<Self>, cx: &App) -> Option<AnyElement> {
        use crate::tasks::RunStatus;
        let theme = cx.theme();
        let (thread_id, tasks) = self.agent_panel.read(cx).thread_tasks()?;
        if tasks.is_empty() {
            return None;
        }
        let thread_machine = self.agent_panel.read(cx).thread_machine(thread_id);
        let thread = Some(thread_id);
        let now = chrono::Local::now().timestamp();
        // Open Settings on its tasks, then do `then` there.
        let in_settings = |then: std::rc::Rc<dyn Fn(&mut crate::settings::Settings, &mut Window, &mut Context<crate::settings::Settings>)>| {
            let workspace = workspace.clone();
            let thread_machine = thread_machine.clone();
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let _ = workspace.update(cx, |this, cx| {
                    this.set_overview_open(false, cx);
                    this.settings.update(cx, |settings, cx| {
                        settings.show_tasks_for(thread_machine.clone(), cx);
                        then(settings, window, cx);
                    });
                    this.open_settings_dialog(window, cx);
                });
            }
        };
        let action = |id: &'static str, icon: IconName, label: &'static str| {
            div().id(id).size(layout::CONTROL).flex_none().rounded(layout::RADIUS)
                .flex().items_center().justify_center()
                .text_color(theme.muted_foreground)
                .cursor_pointer().hover(|this| this.bg(theme.list_hover))
                .aria_label(t(label))
                .child(Icon::new(icon).size(ICON))
        };
        let header = div().mt(layout::SPACE_1).pt(layout::SPACE_1).border_t_1().border_color(theme.border)
            .pl(layout::SPACE_2).flex().items_center().gap(layout::SPACE_1)
            .child(div().flex_1().min_w_0().text_color(theme.muted_foreground).child(t("Scheduled tasks")))
            .child(
                action("overview-tasks-new", IconName::Plus, "New task")
                    .on_click(in_settings(std::rc::Rc::new(move |settings, window, cx| settings.new_task(thread, window, cx)))),
            )
            .child(
                action("overview-tasks-all", IconName::SlidersHorizontal, "All scheduled tasks")
                    .on_click(in_settings(std::rc::Rc::new(|_, _, _| {}))),
            );
        let rows = tasks.into_iter().enumerate().map(|(ix, task)| {
            let dot = match task.last_status {
                RunStatus::Succeeded => Some(theme.success),
                RunStatus::Failed => Some(theme.danger),
                RunStatus::Missed => Some(theme.warning),
                RunStatus::Running => Some(theme.primary),
                RunStatus::Never => None,
            };
            let running = task.last_status == RunStatus::Running;
            let edit = {
                let id = task.id.clone();
                in_settings(std::rc::Rc::new(move |settings, window, cx| settings.edit_task(&id, window, cx)))
            };
            let run = {
                let panel = self.agent_panel.downgrade();
                let id = task.id.clone();
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    let _ = panel.update(cx, |panel, cx| panel.run_task_now(&id, cx));
                }
            };
            let toggle = {
                let panel = self.agent_panel.downgrade();
                let id = task.id.clone();
                move |on: &bool, _: &mut Window, cx: &mut App| {
                    let _ = panel.update(cx, |panel, cx| panel.set_task_enabled(&id, *on, cx));
                }
            };
            div().h(px(44.)).pl(layout::SPACE_2).flex().items_center().gap(layout::SPACE_2).min_w_0()
                .child(
                    div().relative().flex_none()
                        .child(Icon::new(IconName::CalendarClock).size(ICON).text_color(theme.muted_foreground))
                        .when_some(dot, |this, color| this.child(
                            div().absolute().top(px(-2.)).right(px(-2.)).size(px(6.)).rounded_full().bg(color),
                        )),
                )
                .child(
                    div().id(("overview-task", ix)).flex_1().min_w_0().flex().flex_col().cursor_pointer()
                        .child(div().overflow_hidden().text_ellipsis().whitespace_nowrap().child(task.title.clone()))
                        .child(
                            div().text_color(theme.muted_foreground).overflow_hidden().text_ellipsis().whitespace_nowrap()
                                .child(task.summary(now)),
                        )
                        .on_click(edit),
                )
                .child(
                    div().id(("overview-task-run", ix)).size(layout::CONTROL).flex_none().rounded(layout::RADIUS)
                        .flex().items_center().justify_center()
                        .text_color(theme.muted_foreground)
                        .aria_label(t("Run now"))
                        .child(Icon::new(if running { IconName::LoaderCircle } else { IconName::Play }).size(ICON))
                        .when(!running, |this| this.cursor_pointer().hover(|this| this.bg(theme.list_hover)).on_click(run)),
                )
                .child(
                    gpui_kit::component::switch::Switch::new(("overview-task-enabled", ix))
                        .checked(task.enabled)
                        .on_click(toggle),
                )
        });
        Some(div().flex().flex_col().child(header).children(rows).into_any_element())
    }

    fn render_header(&mut self, reserve_window_buttons: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let terminal_mode = self.is_terminal_mode(cx);
        let window_button_inset = if reserve_window_buttons { px(TRAFFIC_LIGHTS_WIDTH) } else { layout::SPACE_2 };
        let project: SharedString = self
            .root
            .as_ref()
            .map(|p| crate::threads::project_label(p))
            .unwrap_or_else(|| t("No project").into())
            .into();
        let current: Option<String> = match self.mode {
            // The agent window shows its tabs instead.
            Mode::Agent => None,
            Mode::Editor => self
                .active_tab
                .and_then(|ix| self.tabs.get(ix))
                .map(|tab| self.relative_path(&tab.path)),
        };

        div()
            .h(layout::HEADER)
            .pt(layout::HEADER_TOP_INSET)
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .pr_2()
            .when(self.mode == Mode::Agent, |this| this.bg(theme.tab_bar))
            .when(self.mode == Mode::Agent, |this| {
                let can_back = self.agent_panel.read(cx).can_navigate(false);
                let can_forward = self.agent_panel.read(cx).can_navigate(true);
                let shown = self.show_sidebar;
                // Left of the tabs, as in Termany: past the window buttons
                // when the sidebar is hidden.
                this.pl(if shown { layout::SPACE_2 } else { window_button_inset })
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .child(
                                chrome_button("toggle-sidebar")
                                    .child(crate::icons::sidebar().size(ICON))
                                    .text_color(theme.muted_foreground)
                                    .on_click(cx.listener(|this, _, window, cx| this.toggle_sidebar(&ToggleSidebar, window, cx)))
                                    .app_tooltip(if shown { t("Hide Sidebar (⌘B)") } else { t("Show Sidebar (⌘B)") }),
                            )
                            .when(!terminal_mode, |this| {
                                this.child(
                                    chrome_button("conversation-back")
                                        .disabled(!can_back)
                                        .child(Icon::new(IconName::ChevronLeft).size(ICON))
                                        .text_color(theme.muted_foreground)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.agent_panel.update(cx, |panel, cx| panel.navigate(false, window, cx));
                                        }))
                                        .app_tooltip(t("Previous conversation")),
                                )
                                .child(
                                    chrome_button("conversation-forward")
                                        .disabled(!can_forward)
                                        .child(Icon::new(IconName::ChevronRight).size(ICON))
                                        .text_color(theme.muted_foreground)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.agent_panel.update(cx, |panel, cx| panel.navigate(true, window, cx));
                                        }))
                                        .app_tooltip(t("Next conversation")),
                                )
                            }),
                    )
            })
            .when(self.mode == Mode::Editor, |this| this.map(|this| {
                if self.show_sidebar {
                    this.pl_4()
                } else {
                    this.pl(window_button_inset).child(
                        chrome_button("show-sidebar")
                            .child(crate::icons::sidebar().size(ICON))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_sidebar(&ToggleSidebar, window, cx)
                            }))
                            .app_tooltip(t("Show Sidebar (⌘B)")),
                    )
                }
            }))
            // The agent window's tabs say enough; the editor names its project.
            .when(self.mode == Mode::Editor, |this| this.child(
                div()
                    .id("breadcrumb-project")
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(|this| this.text_color(theme.foreground))
                    .child(Icon::new(IconName::Folder).size(ICON))
                    .child(div().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(project))
                    .on_click(cx.listener(|this, _, window, cx| this.open_folder(&OpenFolder, window, cx))),
            ))
            .when_some(current, |this, current| {
                this.child(div().text_size(TEXT).text_color(theme.muted_foreground).child("/"))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(TEXT)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(current),
                    )
            })
            .when(self.mode == Mode::Agent, |this| this.child(self.render_chat_tabs(cx)))
            .when(self.mode == Mode::Editor, |this| {
                this.child(Self::drag_region("header-drag"))
                    .child(
                        chrome_button("back-to-codeany")
                            .app_icon(IconName::Code)
                            .on_click(cx.listener(|this, _, window, cx| this.open_editor(&OpenEditor, window, cx)))
                            .app_tooltip(t("Return to CodeAny")),
                    )
            })
            .when(self.mode == Mode::Agent && terminal_mode, |this| {
                this.child(
                    chrome_button("header-split-right")
                        .app_icon(IconName::Columns2)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.terminal_workspace
                                .update(cx, |tw, cx| tw.split_focused_pane(SplitAxis::Horizontal, window, cx));
                        }))
                        .app_tooltip(t("Split Right (⌘D)")),
                )
                .child(
                    chrome_button("header-split-down")
                        .app_icon(IconName::Rows2)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.terminal_workspace
                                .update(cx, |tw, cx| tw.split_focused_pane(SplitAxis::Vertical, window, cx));
                        }))
                        .app_tooltip(t("Split Down (⇧⌘D)")),
                )
            })
            .when(!self.show_sidebar && self.mode == Mode::Agent && !terminal_mode, |this| {
                this.child(self.render_editor_button("header-editor", cx))
            })
            .when(self.mode == Mode::Agent && !terminal_mode, |this| {
                this.child(div().flex_none().child(self.render_project_overview(cx)))
            })
            .when(!self.surfaces.read(cx).is_visible(), |this| {
                this.child(
                    chrome_button("toggle-surfaces")
                        .app_icon(IconName::PanelRight)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.is_terminal_mode(cx) {
                                this.sync_surfaces(window, cx);
                                this.surfaces.update(cx, |surfaces, cx| surfaces.set_visible(true, window, cx));
                                return;
                            }
                            this.sync_agent_surface_location(window, cx);
                            if this.active_bot_chat && !this.surfaces.read(cx).has_open_allowed() {
                                this.surfaces.update(cx, |surfaces, cx| {
                                    if !surfaces.open("terminal", window, cx) {
                                        surfaces.set_visible(true, window, cx);
                                    }
                                });
                            } else {
                                this.surfaces.update(cx, |surfaces, cx| surfaces.set_visible(true, window, cx));
                            }
                        }))
                        .app_tooltip(t("Surfaces (⌥⌘T)")),
                )
            })
    }

    fn sidebar_min_width(&self, cx: &App) -> Pixels {
        if self.mode == Mode::Agent && self.agent_panel.read(cx).sidebar_layout() == SidebarLayout::Left {
            SIDEBAR_MIN + LEFT_RAIL_WIDTH
        } else {
            SIDEBAR_MIN
        }
    }

    /// Reserve the conversation's minimum width before applying the sidebar
    /// preferences. Temporarily narrower panels regain their width as room returns.
    fn side_widths(&self, width: Pixels, surfaces_visible: bool, sidebar_min: Pixels) -> (Pixels, Pixels) {
        let surfaces_min = if surfaces_visible { SURFACES_MIN } else { px(0.) };
        let sidebar = if self.show_sidebar {
            self.sidebar_width
                .max(sidebar_min)
                .min((width - CONVERSATION_MIN - surfaces_min).max(px(0.)))
        } else {
            px(0.)
        };
        let surfaces = if surfaces_visible {
            self.surfaces_width.min((width - sidebar - CONVERSATION_MIN).max(px(0.)))
        } else {
            px(0.)
        };
        (sidebar, surfaces)
    }

    fn resize_panel_at(
        &mut self,
        divider: PanelDivider,
        width: Pixels,
        pointer: Pixels,
        cx: &mut Context<Self>,
    ) {
        let sidebar_min = self.sidebar_min_width(cx);
        let (sidebar, surfaces) = self.side_widths(width, self.surfaces.read(cx).is_visible(), sidebar_min);
        let (preferred, next) = match divider {
            PanelDivider::Sidebar => {
                let max = (width - surfaces - CONVERSATION_MIN).clamp(sidebar_min, SIDEBAR_MAX);
                (&mut self.sidebar_width, pointer.clamp(sidebar_min, max))
            }
            PanelDivider::Surfaces => {
                let max = (width - sidebar - CONVERSATION_MIN).clamp(SURFACES_MIN, SURFACES_MAX);
                (&mut self.surfaces_width, (width - pointer).clamp(SURFACES_MIN, max))
            }
        };
        if *preferred != next {
            *preferred = next;
            cx.notify();
        }
    }

    fn panel_divider(divider: PanelDivider, cx: &Context<Self>) -> impl IntoElement {
        let (id, edge) = match divider {
            PanelDivider::Sidebar => ("sidebar-divider", HandleEdge::Trailing),
            PanelDivider::Surfaces => ("surfaces-divider", HandleEdge::Leading),
        };
        let workspace = cx.entity().downgrade();
        resize_handle(id, Axis::Horizontal)
            .inside(edge)
            .on_drag(divider, move |divider, _, window, cx| {
                // GPUI starts the drag after the pointer has already moved.
                let inset = window_paddings(window);
                let width = window.viewport_size().width - inset.left - inset.right;
                let pointer = window.mouse_position().x - inset.left;
                let _ = workspace.update(cx, |this, cx| this.resize_panel_at(*divider, width, pointer, cx));
                cx.new(|_| *divider)
            })
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // This window's workspace's theme, before anything reads it.
        let choice = self.agent_panel.read(cx).theme_choice();
        crate::style::use_theme(&choice, window, cx);
        let theme = cx.theme().clone();
        self.sync_surface_overlay(window, cx);

        let reserve_window_buttons = !cfg!(target_os = "macos") || !window.is_fullscreen();
        let active_terminal = self.active_terminal_tab(cx);
        let terminal_mode = active_terminal.is_some();
        let content = if let Some(tab_id) = active_terminal {
            self.terminal_workspace
                .update(cx, |tw, cx| tw.render_canvas_for_tab(&tab_id, window, cx))
        } else {
            match self.mode {
                Mode::Agent => crate::panel_views::cached(self.chat_view.clone()).into_any_element(),
                Mode::Editor => self.render_editor_area(cx),
            }
        };

        let center = div()
            .h_full()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(self.render_header(reserve_window_buttons, cx))
            .when_some(self.render_service_upgrade_banner(cx), |this, banner| this.child(banner))
            .child(div().flex_1().w_full().min_h_0().min_w_0().child(content));

        let surfaces_visible = self.surfaces.read(cx).is_visible();
        // Expanded, the panel takes the conversation's place.
        let expanded = self.surfaces.read(cx).is_expanded();
        let inset = window_paddings(window);
        let width = window.viewport_size().width - inset.left - inset.right;
        let sidebar_min = self.sidebar_min_width(cx);
        let (sidebar_width, surfaces_width) = self.side_widths(width, surfaces_visible, sidebar_min);
        let main = div()
            .id("workspace-panels")
            .size_full()
            .flex()
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<PanelDivider>, _, cx| {
                this.resize_panel_at(
                    *event.drag(cx),
                    event.bounds.size.width,
                    event.event.position.x - event.bounds.left(),
                    cx,
                );
            }))
            .when(self.show_sidebar, |main| {
                main.child(
                    div().relative().flex_none().w(sidebar_width).h_full()
                        .child(self.render_sidebar(reserve_window_buttons, cx))
                        .child(Self::panel_divider(PanelDivider::Sidebar, cx)),
                )
            })
            .when(!expanded, |main| main.child(center))
            .when(surfaces_visible && !expanded, |main| {
                main.child(
                    div().relative().flex_none().w(surfaces_width).h_full()
                        .child(self.surfaces.clone())
                        .child(Self::panel_divider(PanelDivider::Surfaces, cx)),
                )
            })
            .when(expanded, |main| main.child(div().flex_1().min_w_0().h_full().child(self.surfaces.clone())));

        let inner = div()
            .when(terminal_mode, |this| {
                this.key_context("TerminalWorkspace")
                    .on_action(cx.listener(|this, _: &SplitPaneRight, window, cx| {
                        this.terminal_workspace.update(cx, |tw, cx| tw.split_focused_pane(SplitAxis::Horizontal, window, cx));
                    }))
                    .on_action(cx.listener(|this, _: &SplitPaneDown, window, cx| {
                        this.terminal_workspace.update(cx, |tw, cx| tw.split_focused_pane(SplitAxis::Vertical, window, cx));
                    }))
                    .on_action(cx.listener(|this, _: &CloseTerminalTab, window, cx| {
                        this.agent_panel.update(cx, |panel, cx| panel.close_tab(None, window, cx));
                    }))
                    .on_action(cx.listener(|this, _: &ToggleZoomPane, window, cx| {
                        this.terminal_workspace.update(cx, |tw, cx| tw.toggle_zoom_pane(window, cx));
                    }))
                    .on_action(cx.listener(|this, _: &EqualizePanes, _, cx| {
                        this.terminal_workspace.update(cx, |tw, cx| tw.equalize_panes(cx));
                    }))
                    .on_action(cx.listener(|this, _: &FocusNextPane, window, cx| {
                        this.terminal_workspace.update(cx, |tw, cx| tw.cycle_pane(1, window, cx));
                    }))
                    .on_action(cx.listener(|this, _: &FocusPrevPane, window, cx| {
                        this.terminal_workspace.update(cx, |tw, cx| tw.cycle_pane(-1, window, cx));
                    }))
                    .on_action(cx.listener(|this, _: &FocusPaneLeft, window, cx| {
                        this.terminal_workspace.update(cx, |tw, cx| tw.focus_pane_in_direction(FocusDirection::Left, window, cx));
                    }))
                    .on_action(cx.listener(|this, _: &FocusPaneRight, window, cx| {
                        this.terminal_workspace.update(cx, |tw, cx| tw.focus_pane_in_direction(FocusDirection::Right, window, cx));
                    }))
                    .on_action(cx.listener(|this, _: &FocusPaneUp, window, cx| {
                        this.terminal_workspace.update(cx, |tw, cx| tw.focus_pane_in_direction(FocusDirection::Up, window, cx));
                    }))
                    .on_action(cx.listener(|this, _: &FocusPaneDown, window, cx| {
                        this.terminal_workspace.update(cx, |tw, cx| tw.focus_pane_in_direction(FocusDirection::Down, window, cx));
                    }))
                    .on_action(cx.listener(|this, _: &NewTerminalPage, window, cx| {
                        this.terminal_workspace.update(cx, |tw, cx| tw.create_page(None, None, window, cx));
                    }))
            })
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(div().flex_1().min_h_0().child(main))
            .when(draws_window_buttons(window), |this| this.child(self.render_window_buttons(window, cx)))
            .when(self.mode == Mode::Editor, |this| {
                this.child(self.render_status_bar(cx))
            });

        div()
            .key_context("Workspace")
            .size_full()
            .on_action(cx.listener(Self::open_folder))
            .on_action(cx.listener(Self::save))
            .on_action(cx.listener(Self::close_tab))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(Self::toggle_git_panel))
            .on_action(cx.listener(Self::toggle_thread_map))
            .on_action(cx.listener(Self::toggle_terminal))
            .on_action(cx.listener(Self::open_surface))
            .on_action(cx.listener(Self::refresh_project))
            .on_action(cx.listener(Self::open_editor))
            .on_action(cx.listener(Self::new_thread))
            .on_action(cx.listener(Self::new_tab))
            .on_action(cx.listener(|this, _: &ReopenTab, window, cx| {
                let tw = this.terminal_workspace.clone();
                this.with_tabs(window, cx, move |panel, window, cx| {
                    panel.reopen_tab_with(|tid, cx| tw.read(cx).has_tab(tid), window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                this.with_tabs(window, cx, |panel, window, cx| panel.cycle_tab(1, window, cx));
            }))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| {
                this.with_tabs(window, cx, |panel, window, cx| panel.cycle_tab(-1, window, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab1, window, cx| {
                this.with_tabs(window, cx, |p, w, cx| p.select_tab(0, w, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab2, window, cx| {
                this.with_tabs(window, cx, |p, w, cx| p.select_tab(1, w, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab3, window, cx| {
                this.with_tabs(window, cx, |p, w, cx| p.select_tab(2, w, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab4, window, cx| {
                this.with_tabs(window, cx, |p, w, cx| p.select_tab(3, w, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab5, window, cx| {
                this.with_tabs(window, cx, |p, w, cx| p.select_tab(4, w, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab6, window, cx| {
                this.with_tabs(window, cx, |p, w, cx| p.select_tab(5, w, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab7, window, cx| {
                this.with_tabs(window, cx, |p, w, cx| p.select_tab(6, w, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab8, window, cx| {
                this.with_tabs(window, cx, |p, w, cx| p.select_tab(7, w, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectLastTab, window, cx| {
                this.with_tabs(window, cx, |panel, window, cx| panel.select_last_tab(window, cx));
            }))
            .on_action(cx.listener(Self::open_settings))
            .on_action(cx.listener(Self::open_usage))
            .on_action(cx.listener(Self::search))
            // Linux has no title bar of its own here: a press anywhere in
            // the header row drags the window once it has moved far enough.
            .when(cfg!(target_os = "linux"), |this| {
                this.on_mouse_down(MouseButton::Left, cx.listener(|this, event: &MouseDownEvent, window, _| {
                    let top = event.position.y - window_paddings(window).top;
                    this.window_drag = (event.click_count == 1 && top < layout::HEADER).then_some(event.position);
                }))
                .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                    let Some(from) = this.window_drag else { return };
                    // Let go, or dragging something of its own, such as a panel divider.
                    if !event.dragging() || cx.has_active_drag() {
                        this.window_drag = None;
                        return;
                    }
                    let moved = event.position - from;
                    if moved.x.abs() > WINDOW_DRAG_SLOP || moved.y.abs() > WINDOW_DRAG_SLOP {
                        this.window_drag = None;
                        window.start_window_move();
                    }
                }))
            })
            .child(inner)
    }
}
