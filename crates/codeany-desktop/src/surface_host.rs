//! The right-hand panel that hosts surface extensions. With nothing open it
//! shows a launcher; opened tabs can add surfaces from their dropdown.

use crate::style::AppButtonStyle as _;

use std::{collections::HashMap, path::PathBuf, rc::Rc};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon,
    menu::{ContextMenuExt as _, DropdownMenu as _},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{
    git,
    i18n::t,
    surfaces::{self, Extension, Host, Request, Surface, SurfaceContext},
};
use crate::style::{
    chrome_button, layout,
    size::{ICON, TAB_ACTION_ICON, TEXT},
};

pub enum SurfaceHostEvent {
    /// Open a file of `machine` (`None`: this one) in the editor.
    OpenFile { machine: Option<String>, path: PathBuf },
    /// Explicitly open a file of `machine` in the CodeAny Editor window.
    OpenInEditor { machine: Option<String>, path: PathBuf },
    /// Show or hide the workspace's sidebar (from the expanded panel).
    ToggleSidebar,
    /// Go to the previous (`false`) or next conversation.
    Navigate(bool),
    /// Submit an interactive Generative UI payload back to an agent thread.
    SubmitToThread { thread_id: u64, text: String },
    /// Scroll a conversation to a specific turn index.
    JumpToTurn { thread_id: u64, turn_ix: usize },
}

/// What the conversation's header offers at its left, which the expanded
/// panel shows in its place.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Chrome {
    pub sidebar_hidden: bool,
    /// Whether there is a previous and a next conversation; `None` where
    /// there are no conversations (the editor window).
    pub navigation: Option<(bool, bool)>,
}

#[derive(Clone)]
enum ClosedSurface {
    Extension(&'static str),
    Preview { machine: Option<String>, path: PathBuf },
}

impl ClosedSurface {
    fn from_open(open: &OpenSurface) -> Self {
        if let Some((machine, path)) = &open.preview {
            Self::Preview {
                machine: machine.clone(),
                path: path.clone(),
            }
        } else {
            Self::Extension(open.extension.manifest().id)
        }
    }
}

struct OpenSurface {
    extension: Rc<dyn Extension>,
    surface: Box<dyn Surface>,
    /// The tab's name when not the extension's, e.g. the agent a terminal runs.
    title: Option<SharedString>,
    /// File target when this tab is a Preview surface (for Reopen Closed Tab).
    preview: Option<(Option<String>, PathBuf)>,
}

/// Maximum number of inactive project scopes kept warm in memory.
const MAX_CACHED_SCOPES: usize = 8;

/// Identifies which workspace/project owns a right-hand panel state.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ScopeKey {
    /// A project workspace on a device (`machine: None` = this device).
    /// Keyed by the canonical project folder (`project_folder`, falling back
    /// to `project`) so conversations and worktrees within the same project
    /// share one panel state.
    Project {
        machine: Option<String>,
        folder: PathBuf,
    },
    /// A private bot chat on a device.
    Bot {
        machine: Option<String>,
        bot: String,
    },
    /// A group bot chat.
    GroupChat {
        machine: Option<String>,
        thread: Option<u64>,
    },
    /// Plain chats without an associated project on a device.
    PlainChat {
        machine: Option<String>,
    },
}

impl ScopeKey {
    fn from_context(ctx: &SurfaceContext) -> Self {
        if ctx.bot_chat {
            if let Some(bot) = ctx.bot.as_ref() {
                return Self::Bot {
                    machine: ctx.machine.clone(),
                    bot: bot.clone(),
                };
            }
            return Self::GroupChat {
                machine: ctx.machine.clone(),
                thread: ctx.active_thread,
            };
        }
        if let Some(folder) = ctx.project_folder.clone().or_else(|| ctx.project.clone()) {
            return Self::Project {
                machine: ctx.machine.clone(),
                folder,
            };
        }
        Self::PlainChat {
            machine: ctx.machine.clone(),
        }
    }
}

struct ScopeState {
    open: Vec<OpenSurface>,
    active: Option<usize>,
    closed: Vec<ClosedSurface>,
    visible: bool,
    launcher: bool,
    expanded: bool,
}

impl ScopeState {
    fn is_empty(&self) -> bool {
        self.open.is_empty()
            && self.closed.is_empty()
            && !self.visible
            && !self.launcher
            && !self.expanded
    }
}

struct ScopeCache<T> {
    entries: HashMap<ScopeKey, T>,
    lru: Vec<ScopeKey>,
    capacity: usize,
}

impl<T> ScopeCache<T> {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            lru: Vec::new(),
            capacity,
        }
    }

    fn take(&mut self, key: &ScopeKey) -> Option<T> {
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
        }
        self.entries.remove(key)
    }

    fn insert(&mut self, key: ScopeKey, value: T) -> Option<(ScopeKey, T)> {
        if let Some(pos) = self.lru.iter().position(|k| k == &key) {
            self.lru.remove(pos);
        }
        self.entries.insert(key.clone(), value);
        self.lru.push(key);
        if self.lru.len() > self.capacity {
            let oldest = self.lru.remove(0);
            return self.entries.remove(&oldest).map(|v| (oldest, v));
        }
        None
    }
}

pub struct SurfaceHost {
    extensions: Vec<Rc<dyn Extension>>,
    scope: ScopeKey,
    scopes: ScopeCache<ScopeState>,
    open: Vec<OpenSurface>,
    active: Option<usize>,
    closed: Vec<ClosedSurface>,
    visible: bool,
    /// Listing the surfaces to open instead of showing the active one.
    launcher: bool,
    launcher_focus: FocusHandle,
    ctx: SurfaceContext,
    /// The panel takes the conversation's room too.
    expanded: bool,
    /// The workspace's header controls, for the expanded panel.
    chrome: Chrome,
    /// Active popup/context menu token used to temporarily hide native webviews.
    menu_id: usize,
    menu_open: bool,
    /// Whether an external GPUI overlay (e.g. model picker, overview popover)
    /// is open and could overlap a native webview in this panel.
    overlay_covered: bool,
}

impl EventEmitter<SurfaceHostEvent> for SurfaceHost {}

impl SurfaceHost {
    pub fn new(include_files: bool, cx: &mut Context<Self>) -> Self {
        let mut extensions = surfaces::builtin();
        if !include_files {
            extensions.retain(|extension| extension.manifest().id != "files");
        }
        let ctx = SurfaceContext::default();
        let scope = ScopeKey::from_context(&ctx);
        Self {
            extensions,
            scope,
            scopes: ScopeCache::new(MAX_CACHED_SCOPES),
            open: Vec::new(),
            active: None,
            closed: Vec::new(),
            visible: false,
            launcher: false,
            launcher_focus: cx.focus_handle(),
            ctx,
            expanded: false,
            chrome: Chrome::default(),
            menu_id: 0,
            menu_open: false,
            overlay_covered: false,
        }
    }

    /// Whether the panel takes room in the window.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn set_chrome(&mut self, chrome: Chrome, cx: &mut Context<Self>) {
        if self.chrome != chrome {
            self.chrome = chrome;
            cx.notify();
        }
    }

    /// Whether the panel is shown in the conversation's place.
    pub fn is_expanded(&self) -> bool {
        self.visible && self.expanded
    }

    fn extension_allowed(&self, id: &str) -> bool {
        if self.ctx.bot_chat {
            return matches!(id, "terminal" | "files" | "preview" | "browser" | "generative_ui" | "thread-map");
        }
        true
    }

    pub fn has_open_allowed(&self) -> bool {
        self.open.iter().any(|o| self.extension_allowed(o.extension.manifest().id))
    }

    fn showing_launcher(&self) -> bool {
        self.launcher
            || self
                .active
                .and_then(|ix| self.open.get(ix))
                .is_none_or(|o| !self.extension_allowed(o.extension.manifest().id))
    }

    /// Stash the current project's panel state and restore the target scope's
    /// panel state (or an empty default state if never opened before).
    fn switch_scope(&mut self, next_scope: ScopeKey, window: &mut Window, cx: &mut Context<Self>) {
        if self.scope == next_scope {
            return;
        }
        // Deactivate all open surfaces in the outgoing scope so native
        // webviews and screen mirrors hide cleanly before swapping.
        for open in &self.open {
            open.surface.set_active(false, window, cx);
        }
        let outgoing = ScopeState {
            open: std::mem::take(&mut self.open),
            active: self.active.take(),
            closed: std::mem::take(&mut self.closed),
            visible: std::mem::replace(&mut self.visible, false),
            launcher: std::mem::replace(&mut self.launcher, false),
            expanded: std::mem::replace(&mut self.expanded, false),
        };
        let prev_scope = std::mem::replace(&mut self.scope, next_scope.clone());
        if !outgoing.is_empty() {
            let _evicted = self.scopes.insert(prev_scope, outgoing);
        }
        if let Some(restored) = self.scopes.take(&next_scope) {
            self.open = restored.open;
            self.active = restored.active;
            self.closed = restored.closed;
            self.visible = restored.visible;
            self.launcher = restored.launcher;
            self.expanded = restored.expanded;
        }
    }

    /// Every surface follows the conversation to its folder and device,
    /// isolating panel tabs and visibility per project scope.
    pub fn set_location(&mut self, mut location: SurfaceContext, window: &mut Window, cx: &mut Context<Self>) {
        let next_scope = ScopeKey::from_context(&location);
        let scope_changed = next_scope != self.scope;
        let Some(device) = location.machine.clone() else {
            if !location.bot_chat {
                location.git_root = location.project.as_deref().and_then(|p| git::toplevel(None, p));
            }
            if scope_changed {
                self.switch_scope(next_scope, window, cx);
            }
            self.set_context(location, scope_changed, window, cx);
            return;
        };
        if !scope_changed
            && self.ctx.machine == location.machine
            && self.ctx.project == location.project
            && self.ctx.bot == location.bot
            && self.ctx.thread == location.thread
            && self.ctx.bot_chat == location.bot_chat
            && self.ctx.active_thread == location.active_thread
            && self.ctx.active_turn == location.active_turn
        {
            if self.ctx.project_folder != location.project_folder {
                self.set_context(
                    SurfaceContext { project_folder: location.project_folder, ..self.ctx.clone() },
                    false,
                    window,
                    cx,
                );
            }
            return;
        }
        // Only the active thread or viewport turn changed on a remote machine:
        // preserve the already-resolved `git_root` instead of re-probing over SSH.
        if !scope_changed
            && self.ctx.machine == location.machine
            && self.ctx.project == location.project
            && self.ctx.bot == location.bot
            && self.ctx.thread == location.thread
            && self.ctx.bot_chat == location.bot_chat
        {
            let ctx = SurfaceContext {
                project_folder: location.project_folder,
                active_thread: location.active_thread,
                active_turn: location.active_turn,
                ..self.ctx.clone()
            };
            self.set_context(ctx, false, window, cx);
            return;
        }
        // Its work tree is a round trip away: surfaces open without it and
        // hear of it when it is known.
        let project = (!location.bot_chat).then(|| location.project.clone()).flatten();
        if scope_changed {
            self.switch_scope(next_scope, window, cx);
        }
        self.set_context(location, scope_changed, window, cx);
        let Some(project) = project else { return };
        cx.spawn_in(window, async move |this, cx| {
            let git_root = cx
                .background_executor()
                .spawn({
                    let (device, project) = (device.clone(), project.clone());
                    async move { git::toplevel(Some(&device), &project) }
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                // Moved on meanwhile.
                if this.ctx.machine.as_ref() == Some(&device)
                    && this.ctx.project.as_ref() == Some(&project)
                    && !this.ctx.bot_chat
                    && git_root.is_some()
                {
                    let ctx = SurfaceContext { git_root, ..this.ctx.clone() };
                    this.set_context(ctx, false, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn set_context(&mut self, ctx: SurfaceContext, reactivate: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.ctx = ctx.clone();
        let occluded = self.is_occluded();
        for open in &self.open {
            open.surface.set_context(&ctx, window, cx);
            if reactivate {
                open.surface.set_occluded(occluded, window, cx);
            }
        }
        let mut switched_active = false;
        if let Some(ix) = self.active
            && let Some(open) = self.open.get(ix)
            && !self.extension_allowed(open.extension.manifest().id)
        {
            open.surface.set_active(false, window, cx);
            let next = self.open.iter().position(|o| self.extension_allowed(o.extension.manifest().id));
            self.active = next;
            switched_active = true;
        }
        if (reactivate || switched_active)
            && self.visible
            && !self.showing_launcher()
            && let Some(open) = self.active.and_then(|ix| self.open.get(ix))
        {
            open.surface.set_occluded(occluded, window, cx);
            // Avoid stealing keyboard focus from the sidebar or composer when
            // passively switching back to a project whose active tab is a terminal.
            if !reactivate || open.extension.manifest().id != "terminal" {
                open.surface.set_active(true, window, cx);
            }
        }
        cx.notify();
    }

    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for open in &self.open {
            open.surface.refresh(window, cx);
        }
    }

    /// Lightweight update when the user scrolls the conversation viewport to a
    /// different turn, avoiding git/directory re-probing.
    pub fn set_active_turn(&mut self, turn_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.ctx.active_turn == Some(turn_ix) {
            return;
        }
        self.ctx.active_turn = Some(turn_ix);
        let ctx = self.ctx.clone();
        for open in &self.open {
            if open.extension.manifest().id == "thread-map" {
                open.surface.set_context(&ctx, window, cx);
            }
        }
    }

    /// Save unsaved edits in the currently active surface, if it supports saving.
    pub fn save_active(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.visible || self.showing_launcher() {
            return false;
        }
        let Some(open) = self.active.and_then(|ix| self.open.get(ix)) else {
            return false;
        };
        open.surface.save(window, cx)
    }

    fn index_of(&self, id: &str) -> Option<usize> {
        // Named terminal tabs are dedicated to commands or agent sessions.
        self.open.iter().position(|o| o.extension.manifest().id == id && o.title.is_none())
    }

    fn host(&self, cx: &Context<Self>) -> Host {
        let weak = cx.entity().downgrade();
        Host::new(move |request, window, cx| {
            // Surfaces often issue requests from inside their own click or
            // subscriber callbacks while still leased; defer so switching tabs
            // or updating contexts runs after the caller releases its lease.
            let weak = weak.clone();
            window.defer(cx, move |window, cx| {
                weak.update(cx, |this, cx| this.handle(request, window, cx)).ok();
            });
        })
    }

    /// Show a surface, opening it if needed. Returns whether it is shown.
    pub fn open(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.extension_allowed(id) {
            return false;
        }
        if let Some(ix) = self.index_of(id) {
            self.visible = true;
            self.activate(ix, window, cx);
            return true;
        }
        let Some(extension) = self.extensions.iter().find(|e| e.manifest().id == id).cloned() else {
            return false;
        };
        if extension.unavailable(&self.ctx).is_some() {
            return false;
        }
        let host = self.host(cx);
        let surface = extension.build(&self.ctx, host, window, cx);
        self.open.push(OpenSurface { extension, surface, title: None, preview: None });
        self.visible = true;
        self.activate(self.open.len() - 1, window, cx);
        true
    }

    /// Open another of a surface that can be open more than once (a new
    /// terminal), or show the one there is otherwise.
    fn open_another(&mut self, id: &str, title: Option<SharedString>, window: &mut Window, cx: &mut Context<Self>) -> Option<usize> {
        if !self.extension_allowed(id) {
            return None;
        }
        let extension = self.extensions.iter().find(|e| e.manifest().id == id).cloned()?;
        if !extension.multiple() {
            return self.open(id, window, cx).then(|| self.index_of(id)).flatten();
        }
        if extension.unavailable(&self.ctx).is_some() {
            return None;
        }
        let host = self.host(cx);
        let surface = extension.build(&self.ctx, host, window, cx);
        self.open.push(OpenSurface { extension, surface, title, preview: None });
        self.visible = true;
        let ix = self.open.len() - 1;
        self.activate(ix, window, cx);
        Some(ix)
    }

    /// A tab's name: its own, or the extension's, numbered from the second
    /// of the same kind on ("Terminal 2").
    fn tab_title(&self, ix: usize) -> SharedString {
        let open = &self.open[ix];
        if let Some(title) = &open.title {
            return title.clone();
        }
        let id = open.extension.manifest().id;
        let name = t(open.extension.manifest().name);
        let same = self.open[..ix].iter().filter(|o| o.title.is_none() && o.extension.manifest().id == id).count();
        if same == 0 { name.into() } else { format!("{name} {}", same + 1).into() }
    }

    /// Open a terminal on `machine` (`None` = this device), optionally running
    /// `command` immediately, independent of whichever device the active workspace shows.
    pub fn run_in_terminal(
        &mut self,
        machine: Option<String>,
        command: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let base_title = command
            .map(surfaces::command_title)
            .unwrap_or_else(|| t("Terminal").to_string());
        let title: SharedString = match machine.as_deref() {
            Some(m) => format!("{} · {}", crate::remote::name_of(m), base_title).into(),
            None => base_title.into(),
        };
        let surface = cx.new(|cx| surfaces::TerminalSurface::for_command(machine, command, cx));
        self.show_terminal_session(title, surface, window, cx);
        true
    }

    pub(crate) fn show_terminal_session(
        &mut self,
        title: SharedString,
        terminal: Entity<surfaces::TerminalSurface>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(extension) = self.extensions.iter().find(|e| e.manifest().id == "terminal").cloned() else { return };
        let host = self.host(cx);
        terminal.update(cx, |surface, cx| surface.set_host(host, window, cx));
        self.open.push(OpenSurface { extension, surface: Box::new(terminal), title: Some(title), preview: None });
        self.visible = true;
        self.activate(self.open.len() - 1, window, cx);
    }

    /// Open a file in a Preview tab in the side panel, reusing its existing tab
    /// if the same `(machine, path)` is already open.
    pub fn preview_file(
        &mut self,
        machine: Option<String>,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = self.open.iter().position(|o| {
            o.extension.manifest().id == "preview" && o.surface.matches_file(&machine, &path, cx)
        }) {
            self.visible = true;
            self.activate(ix, window, cx);
            self.open[ix].surface.refresh(window, cx);
            return;
        }
        let Some(extension) = self.extensions.iter().find(|e| e.manifest().id == "preview").cloned() else {
            return;
        };
        let host = self.host(cx);
        let preview = Some((machine.clone(), path.clone()));
        let surface: Box<dyn Surface> = Box::new(cx.new(|cx| {
            surfaces::PreviewSurface::new(machine, path, host, window, cx)
        }));
        self.open.push(OpenSurface { extension, surface, title: None, preview });
        self.visible = true;
        self.activate(self.open.len() - 1, window, cx);
    }

    /// Open a sandboxed Generative UI WebView tab beside the conversation
    /// (for interactive charts, maps, or custom HTML/CSS/JS widgets).
    pub fn open_generative_ui(
        &mut self,
        thread_id: u64,
        title: String,
        card: codeany_core::ui_cards::UiCard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(extension) = self
            .extensions
            .iter()
            .find(|e| e.manifest().id == "generative_ui")
            .cloned()
        else {
            return;
        };
        let host = self.host(cx);
        let tab_title: SharedString = title.clone().into();
        let surface: Box<dyn Surface> = Box::new(cx.new(|cx| {
            surfaces::GenerativeUiSurface::new(thread_id, title, card, host, window, cx)
        }));
        self.open.push(OpenSurface {
            extension,
            surface,
            title: Some(tab_title),
            preview: None,
        });
        self.visible = true;
        self.activate(self.open.len() - 1, window, cx);
    }

    /// Open `dir` in the right-hand Files surface (revealing it inside the
    /// active workspace tree when possible, or rooting the tree at `dir`).
    pub fn open_directory(
        &mut self,
        machine: Option<String>,
        dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.extension_allowed("files") {
            return;
        }
        if let Some(ix) = self.index_of("files") {
            self.visible = true;
            self.activate(ix, window, cx);
            self.open[ix].surface.open_directory(machine, &dir, window, cx);
            return;
        }
        let Some(extension) = self.extensions.iter().find(|e| e.manifest().id == "files").cloned() else {
            return;
        };
        let host = self.host(cx);
        let surface = extension.build(&self.ctx, host, window, cx);
        surface.open_directory(machine, &dir, window, cx);
        self.open.push(OpenSurface { extension, surface, title: None, preview: None });
        self.visible = true;
        self.activate(self.open.len() - 1, window, cx);
    }

    /// Open `url` in the right-hand Browser surface for `machine` (`None` = local,
    /// `Some(device)` = that remote device or VPS's Chromium browser).
    pub fn open_url_on(
        &mut self,
        machine: Option<String>,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ctx.machine != machine {
            let mut next = self.ctx.clone();
            next.machine = machine;
            self.set_context(next, false, window, cx);
        }
        if self.open("browser", window, cx)
            && let Some(ix) = self.index_of("browser")
        {
            self.open[ix].surface.open_url(&url, window, cx);
        }
    }

    /// For ⌘J and the like: show the surface, or hide the panel if it is
    /// already what the panel shows.
    pub fn toggle(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let showing = self.is_visible()
            && self.active.and_then(|ix| self.open.get(ix)).is_some_and(|o| o.extension.manifest().id == id && o.title.is_none());
        if showing {
            self.set_visible(false, window, cx);
        } else {
            self.open(id, window, cx);
        }
    }

    /// Show or hide the panel; shown with nothing open, it lists the surfaces.
    pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.visible = visible;
        if !visible {
            self.expanded = false;
        }
        let launcher = self.showing_launcher();
        if let Some(open) = self.active.and_then(|ix| self.open.get(ix)) {
            open.surface.set_occluded(self.is_occluded(), window, cx);
            open.surface.set_active(visible && !launcher, window, cx);
        }
        if visible && launcher {
            self.launcher_focus.focus(window, cx);
        }
        cx.notify();
    }

    /// ⌥⌘T: list the surfaces in the panel; again hides the panel.
    pub fn show_launcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible && self.showing_launcher() {
            self.set_visible(false, window, cx);
            return;
        }
        self.launcher = true;
        self.set_visible(true, window, cx);
    }

    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.launcher = false;
        if let Some(previous) = self.active.filter(|&p| p != ix).and_then(|p| self.open.get(p)) {
            previous.surface.set_active(false, window, cx);
        }
        self.active = Some(ix);
        if let Some(open) = self.open.get(ix) {
            open.surface.set_occluded(self.is_occluded(), window, cx);
            open.surface.set_active(true, window, cx);
        }
        cx.notify();
    }

    fn record_closed(&mut self, entry: ClosedSurface) {
        self.closed.push(entry);
        if self.closed.len() > 20 {
            self.closed.remove(0);
        }
    }

    fn is_occluded(&self) -> bool {
        self.menu_open || self.overlay_covered
    }

    fn sync_occluded(&self, window: &mut Window, cx: &mut Context<Self>) {
        let occluded = self.is_occluded();
        for open in &self.open {
            open.surface.set_occluded(occluded, window, cx);
        }
    }

    pub fn set_overlay_covered(&mut self, covered: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_covered != covered {
            self.overlay_covered = covered;
            self.sync_occluded(window, cx);
        }
    }

    fn open_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> usize {
        self.menu_id = self.menu_id.wrapping_add(1);
        self.menu_open = true;
        self.sync_occluded(window, cx);
        self.menu_id
    }

    fn close_menu(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu_id == id {
            self.menu_open = false;
            self.sync_occluded(window, cx);
        }
    }

    fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.open.len() {
            return;
        }
        let closed = self.open.remove(ix);
        self.record_closed(ClosedSurface::from_open(&closed));
        closed.surface.set_active(false, window, cx);
        self.active = match self.active {
            _ if self.open.is_empty() => None,
            Some(active) if active > ix => Some(active - 1),
            Some(active) if active == ix => {
                // Pick the nearest remaining allowed tab.
                (ix..self.open.len())
                    .chain((0..ix).rev())
                    .find(|&i| self.extension_allowed(self.open[i].extension.manifest().id))
            }
            other => other,
        };
        if let Some(ix) = self.active.filter(|_| !self.launcher) {
            self.activate(ix, window, cx);
        } else if self.active.is_none() {
            self.launcher_focus.focus(window, cx);
        }
        cx.notify();
    }

    fn close_other_tabs(&mut self, keep_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if keep_ix >= self.open.len() {
            return;
        }
        let to_close: Vec<usize> = self
            .open
            .iter()
            .enumerate()
            .filter(|&(i, open)| i != keep_ix && self.extension_allowed(open.extension.manifest().id))
            .map(|(i, _)| i)
            .collect();
        if to_close.is_empty() {
            return;
        }
        for &i in &to_close {
            let entry = ClosedSurface::from_open(&self.open[i]);
            self.record_closed(entry);
        }
        let mut new_keep = keep_ix;
        for &i in to_close.iter().rev() {
            let closed = self.open.remove(i);
            closed.surface.set_active(false, window, cx);
            if i < new_keep {
                new_keep -= 1;
            }
        }
        self.activate(new_keep, window, cx);
    }

    fn close_tabs_to_right(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.open.len() {
            return;
        }
        let to_close: Vec<usize> = self
            .open
            .iter()
            .enumerate()
            .filter(|&(i, open)| i > ix && self.extension_allowed(open.extension.manifest().id))
            .map(|(i, _)| i)
            .collect();
        if to_close.is_empty() {
            return;
        }
        for &i in &to_close {
            let entry = ClosedSurface::from_open(&self.open[i]);
            self.record_closed(entry);
        }
        let active_removed = self.active.is_some_and(|a| to_close.contains(&a));
        let mut new_active = self.active;
        for &i in to_close.iter().rev() {
            let closed = self.open.remove(i);
            closed.surface.set_active(false, window, cx);
            if let Some(a) = new_active
                && i < a
            {
                new_active = Some(a - 1);
            }
        }
        if active_removed {
            self.activate(ix, window, cx);
        } else {
            self.active = new_active;
            cx.notify();
        }
    }

    fn reopen_closed_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(entry) = self.closed.pop() {
            match entry {
                ClosedSurface::Preview { machine, path } => {
                    self.preview_file(machine, path, window, cx);
                    return;
                }
                ClosedSurface::Extension(id) => {
                    if self.open_another(id, None, window, cx).is_some() {
                        return;
                    }
                }
            }
        }
    }

    fn handle(&mut self, request: Request, window: &mut Window, cx: &mut Context<Self>) {
        match request {
            Request::OpenFile(path) => cx.emit(SurfaceHostEvent::OpenFile { machine: self.ctx.machine.clone(), path }),
            Request::OpenInEditor { machine, path } => cx.emit(SurfaceHostEvent::OpenInEditor { machine, path }),
            Request::OpenUrl(url) => {
                if self.open("browser", window, cx) {
                    if let Some(ix) = self.index_of("browser") {
                        self.open[ix].surface.open_url(&url, window, cx);
                    }
                }
            }
            Request::OpenUrlOn { machine, url } => {
                self.open_url_on(machine, url, window, cx);
            }
            Request::SubmitToThread { thread_id, text } => {
                cx.emit(SurfaceHostEvent::SubmitToThread { thread_id, text });
            }
            Request::JumpToTurn { thread_id, turn_ix } => {
                cx.emit(SurfaceHostEvent::JumpToTurn { thread_id, turn_ix });
            }
        }
    }

    fn add_surface_menu(&self, cx: &Context<Self>) -> impl IntoElement {
        let host = cx.entity().downgrade();
        chrome_button("add-surface")
            .child(Icon::new(IconName::Plus).size(TAB_ACTION_ICON))
            .accessibility_label(t("Open a surface"))
            .dropdown_menu({
                let host = host.clone();
                move |menu, _, cx| {
                    let Some(entity) = host.upgrade() else { return menu };
                    let this = entity.read(cx);
                    let ssh = this.ctx.machine.as_deref().is_some_and(crate::ssh::is_ssh);
                    this.extensions.iter().fold(menu, |menu, extension| {
                        if !extension.listed() {
                            return menu;
                        }
                        let manifest = extension.manifest();
                        let id = manifest.id;
                        if !this.extension_allowed(id) || (ssh && !matches!(id, "terminal" | "browser" | "thread-map")) {
                            return menu;
                        }
                        if this.index_of(id).is_none() && extension.unavailable(&this.ctx).is_some() {
                            return menu;
                        }
                        let host = host.clone();
                        menu.item(
                            crate::style::menu_item_with_icon(t(manifest.name), manifest.icon.clone())
                                .on_click(move |_, window, cx| {
                                    let _ = host.update(cx, |this, cx| this.open_another(id, None, window, cx));
                                }),
                        )
                    })
                }
            })
            .on_open_change(move |open, window, cx| {
                let _ = host.update(cx, |this, cx| {
                    if *open {
                        this.open_menu(window, cx);
                    } else {
                        let id = this.menu_id;
                        this.close_menu(id, window, cx);
                    }
                });
            })
    }

    /// The available surfaces to open, each with its key.
    fn render_launcher(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let items: Vec<_> = self
            .extensions
            .iter()
            .filter(|extension| {
                extension.listed()
                    && self.extension_allowed(extension.manifest().id)
                    && extension.unavailable(&self.ctx).is_none()
            })
            .map(|extension| extension.manifest())
            .collect();
        let keys: Vec<(char, &'static str)> = items
            .iter()
            .map(|m| (m.key, m.id))
            .collect();
        div()
            .id("surface-launcher")
            .size_full()
            .track_focus(&self.launcher_focus)
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                let keys_down = &event.keystroke;
                if keys_down.modifiers.platform || keys_down.modifiers.control || keys_down.modifiers.alt {
                    return;
                }
                let mut chars = keys_down.key.chars();
                let (Some(ch), None) = (chars.next(), chars.next()) else { return };
                if let Some((_, id)) = keys.iter().find(|(key, _)| key.eq_ignore_ascii_case(&ch)) {
                    cx.stop_propagation();
                    this.open_another(id, None, window, cx);
                }
            }))
            .p_3()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .px_3()
                    .pb_2()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Open a surface")),
            )
            .children(items.into_iter().map(|m| {
                let open = self.index_of(m.id).is_some();
                let id = m.id;
                div()
                    .id(m.id)
                    .h(px(36.))
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded_lg()
                    .text_size(TEXT)
                    .cursor_pointer()
                    .hover(|this| this.bg(theme.list_hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_another(id, None, window, cx);
                    }))
                    .child(Icon::new(m.icon.clone()).size(ICON))
                    .child(div().flex_1().child(t(m.name)))
                    .when(open, |this| this.child(div().size(px(6.)).rounded_full().bg(theme.primary)))
                    .child(
                        div()
                            .size(px(22.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_md()
                            .bg(theme.secondary)
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(m.key.to_string()),
                    )
            }))
            .into_any_element()
    }
}

impl Render for SurfaceHost {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        // Expanded, the panel's header starts with what the conversation's
        // has at its left: the sidebar's toggle and the conversation
        // arrows; past the window buttons when the sidebar is hidden.
        let leading = self.expanded;
        let chrome = self.chrome;
        let window_buttons = if !cfg!(target_os = "macos") || !window.is_fullscreen() {
            px(crate::workspace::TRAFFIC_LIGHTS_WIDTH)
        } else {
            layout::SPACE_2
        };
        let launcher = self.showing_launcher();
        let content = if launcher {
            Some(self.render_launcher(cx))
        } else {
            self.active.and_then(|ix| self.open.get(ix)).map(|o| o.surface.view().into_any_element())
        };
        let visible_tabs: Vec<usize> = self
            .open
            .iter()
            .enumerate()
            .filter(|(_, open)| self.extension_allowed(open.extension.manifest().id))
            .map(|(ix, _)| ix)
            .collect();
        let has_visible_tabs = !visible_tabs.is_empty();
        let visible_count = visible_tabs.len();
        let tabs = visible_tabs.into_iter().enumerate().map(|(visible_pos, ix)| {
            let open = &self.open[ix];
            let m = open.extension.manifest();
            let active = !launcher && self.active == Some(ix);
            let has_others = visible_count > 1;
            let has_right = visible_pos + 1 < visible_count;
            let host = cx.entity().downgrade();
            div()
                .id(("surface-tab", ix))
                .group("surface-tab")
                .flex_none()
                .h(layout::CONTROL)
                .pl_2()
                .pr_1()
                .flex()
                .items_center()
                .gap(px(6.))
                .rounded_md()
                .text_size(TEXT)
                .whitespace_nowrap()
                .cursor_pointer()
                .when(active, |this| this.bg(theme.list_active).text_color(theme.foreground))
                .when(!active, |this| {
                    this.text_color(theme.muted_foreground)
                        .hover(|this| this.bg(theme.list_hover))
                })
                .child(Icon::new(m.icon.clone()).size(ICON))
                .child(div().max_w(px(160.)).overflow_hidden().text_ellipsis().child(self.tab_title(ix)))
                .child(
                    div()
                        .id(("close-surface", ix))
                        .size(px(18.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_sm()
                        .invisible()
                        .when(active, |this| this.visible())
                        .group_hover("surface-tab", |this| this.visible())
                        .hover(|this| this.bg(theme.list_hover))
                        .child(Icon::new(IconName::X).size(TAB_ACTION_ICON))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close(ix, window, cx);
                        })),
                )
                .on_mouse_down(MouseButton::Middle, cx.listener(move |this, _, window, cx| {
                    this.close(ix, window, cx);
                }))
                .on_click(cx.listener(move |this, _, window, cx| this.activate(ix, window, cx)))
                .context_menu(move |menu, window, cx| {
                    let has_closed = host.upgrade().is_some_and(|e| !e.read(cx).closed.is_empty());
                    let menu_id = host.update(cx, |this, cx| this.open_menu(window, cx)).ok();
                    if let Some(menu_id) = menu_id {
                        let menu_entity = cx.entity();
                        let host_dismiss = host.clone();
                        cx.subscribe_in(&menu_entity, window, move |_, _, _: &DismissEvent, window, cx| {
                            let _ = host_dismiss.update(cx, |this, cx| this.close_menu(menu_id, window, cx));
                        })
                        .detach();
                    }
                    let (close, others, right, reopen) =
                        (host.clone(), host.clone(), host.clone(), host.clone());
                    menu.item(crate::style::menu_item(t("Close Tab")).on_click(move |_, window, cx| {
                        close.update(cx, |this, cx| this.close(ix, window, cx)).ok();
                    }))
                    .item(
                        crate::style::menu_item(t("Close Other Tabs"))
                            .disabled(!has_others)
                            .on_click(move |_, window, cx| {
                                others.update(cx, |this, cx| this.close_other_tabs(ix, window, cx)).ok();
                            }),
                    )
                    .item(
                        crate::style::menu_item(t("Close Tabs to the Right"))
                            .disabled(!has_right)
                            .on_click(move |_, window, cx| {
                                right.update(cx, |this, cx| this.close_tabs_to_right(ix, window, cx)).ok();
                            }),
                    )
                    .separator()
                    .item(
                        crate::style::menu_item(t("Reopen Closed Tab"))
                            .disabled(!has_closed)
                            .on_click(move |_, window, cx| {
                                reopen.update(cx, |this, cx| this.reopen_closed_tab(window, cx)).ok();
                            }),
                    )
                })
        });
        div()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(theme.background)
            .border_l_1()
            .border_color(theme.border)
            .child(
                div()
                    .h(layout::HEADER)
                    .pt(layout::HEADER_TOP_INSET)
                    .flex_none()
                    .px_2()
                    .when(leading && chrome.sidebar_hidden, |this| this.pl(window_buttons))
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(leading, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .mr_1()
                                .child(
                                    chrome_button("surfaces-toggle-sidebar")
                                        .child(crate::icons::sidebar().size(ICON))
                                        .text_color(theme.muted_foreground)
                                        .on_click(cx.listener(|_, _, _, cx| cx.emit(SurfaceHostEvent::ToggleSidebar)))
                                        .app_tooltip(if chrome.sidebar_hidden { t("Show Sidebar (⌘B)") } else { t("Hide Sidebar (⌘B)") }),
                                )
                                .when_some(chrome.navigation, |this, (back, forward)| {
                                    this.child(
                                        chrome_button("surfaces-conversation-back")
                                            .disabled(!back)
                                            .child(Icon::new(IconName::ChevronLeft).size(ICON))
                                            .text_color(theme.muted_foreground)
                                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SurfaceHostEvent::Navigate(false))))
                                            .app_tooltip(t("Previous conversation")),
                                    )
                                    .child(
                                        chrome_button("surfaces-conversation-forward")
                                            .disabled(!forward)
                                            .child(Icon::new(IconName::ChevronRight).size(ICON))
                                            .text_color(theme.muted_foreground)
                                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SurfaceHostEvent::Navigate(true))))
                                            .app_tooltip(t("Next conversation")),
                                    )
                                }),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .id("surface-tabs")
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .overflow_x_scroll()
                                    .children(tabs),
                            )
                            .when(has_visible_tabs, |this| this.child(self.add_surface_menu(cx))),
                    )
                    .child(
                        // The panel in the conversation's place, beside the sidebar.
                        chrome_button("expand-surfaces")
                            .app_icon(if self.expanded { IconName::Minimize } else { IconName::Maximize })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.expanded = !this.expanded;
                                cx.notify();
                            }))
                            .app_tooltip(if self.expanded { t("Show the conversation") } else { t("Expand panel") }),
                    )
                    .child(
                        chrome_button("hide-surfaces")
                            .app_icon(IconName::PanelRight)
                            .on_click(cx.listener(|this, _, window, cx| this.set_visible(false, window, cx)))
                            .app_tooltip(t("Hide panel")),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_hidden()
                    .when_some(content, |this, view| this.child(view)),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::surfaces::SurfaceContext;

    use super::{ScopeCache, ScopeKey};

    #[test]
    fn scope_key_groups_same_project_worktrees_and_separates_projects_and_devices() {
        let main_ctx = SurfaceContext {
            machine: None,
            project: Some(PathBuf::from("/code/app")),
            project_folder: Some(PathBuf::from("/code/app")),
            ..Default::default()
        };
        let worktree_ctx = SurfaceContext {
            machine: None,
            project: Some(PathBuf::from("/code/app-wt")),
            project_folder: Some(PathBuf::from("/code/app")),
            ..Default::default()
        };
        let other_project_ctx = SurfaceContext {
            machine: None,
            project: Some(PathBuf::from("/code/thinkany")),
            project_folder: Some(PathBuf::from("/code/thinkany")),
            ..Default::default()
        };
        let remote_same_path_ctx = SurfaceContext {
            machine: Some("mbp".into()),
            project: Some(PathBuf::from("/code/app")),
            project_folder: Some(PathBuf::from("/code/app")),
            ..Default::default()
        };

        assert_eq!(ScopeKey::from_context(&main_ctx), ScopeKey::from_context(&worktree_ctx));
        assert_ne!(ScopeKey::from_context(&main_ctx), ScopeKey::from_context(&other_project_ctx));
        assert_ne!(ScopeKey::from_context(&main_ctx), ScopeKey::from_context(&remote_same_path_ctx));
    }

    #[test]
    fn scope_key_separates_bots_group_chats_and_plain_chats() {
        let bot_a = SurfaceContext {
            bot_chat: true,
            bot: Some("alice".into()),
            ..Default::default()
        };
        let bot_b = SurfaceContext {
            bot_chat: true,
            bot: Some("bob".into()),
            ..Default::default()
        };
        let group_1 = SurfaceContext {
            bot_chat: true,
            active_thread: Some(10),
            ..Default::default()
        };
        let group_2 = SurfaceContext {
            bot_chat: true,
            active_thread: Some(20),
            ..Default::default()
        };
        let plain = SurfaceContext::default();

        assert_ne!(ScopeKey::from_context(&bot_a), ScopeKey::from_context(&bot_b));
        assert_ne!(ScopeKey::from_context(&bot_a), ScopeKey::from_context(&group_1));
        assert_ne!(ScopeKey::from_context(&group_1), ScopeKey::from_context(&group_2));
        assert_ne!(ScopeKey::from_context(&group_1), ScopeKey::from_context(&plain));
    }

    #[test]
    fn scope_cache_evicts_least_recently_used() {
        let mut cache = ScopeCache::new(2);
        let k1 = ScopeKey::Project { machine: None, folder: PathBuf::from("/a") };
        let k2 = ScopeKey::Project { machine: None, folder: PathBuf::from("/b") };
        let k3 = ScopeKey::Project { machine: None, folder: PathBuf::from("/c") };

        assert!(cache.insert(k1.clone(), "a").is_none());
        assert!(cache.insert(k2.clone(), "b").is_none());
        // Touch k1 so k2 becomes least recently used.
        assert_eq!(cache.take(&k1), Some("a"));
        assert!(cache.insert(k1.clone(), "a").is_none());

        let evicted = cache.insert(k3.clone(), "c");
        assert_eq!(evicted, Some((k2.clone(), "b")));
        assert_eq!(cache.take(&k2), None);
        assert_eq!(cache.take(&k1), Some("a"));
        assert_eq!(cache.take(&k3), Some("c"));
    }
}
