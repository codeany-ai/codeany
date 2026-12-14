//! Surfaces: the panels that open beside a conversation (browser, terminal,
//! files, diff, pull request, device). Each one is an extension: a
//! [`Manifest`] that says what it is, a check for whether it can open in the
//! current context, and a view it builds on demand.
//!
//! Extensions are compiled in and listed in [`builtin`]. The API keeps hosts
//! and extensions apart — an extension only sees a [`SurfaceContext`] and asks
//! the host for anything beyond its own view through [`Host`] — so other
//! kinds of extension (out of process, scripted) can implement it later.

#[cfg(feature = "artifacts")]
mod artifacts;
mod browser;
mod device;
mod diff;
mod files;
pub(crate) mod generative_ui;
pub(crate) mod preview;
mod pull_request;
mod terminal;
mod thread_map;

pub(crate) use generative_ui::GenerativeUiSurface;
pub(crate) use preview::PreviewSurface;
pub(crate) use terminal::{TerminalSurface, command_title};

use std::{path::PathBuf, rc::Rc};

use gpui_kit::assets::IconName;
use gpui_kit::*;
use crate::style::size::TEXT;

/// What every surface knows about where it is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SurfaceContext {
    /// The device the workspace is on; `None` is this one. The folders
    /// below are folders there.
    pub machine: Option<String>,
    /// The open project, if any.
    pub project: Option<PathBuf>,
    /// The named project folder, before resolving a conversation’s worktree.
    pub project_folder: Option<PathBuf>,
    /// The project's git work tree, if it is in one.
    pub git_root: Option<PathBuf>,
    /// The active conversation is a private bot chat or a group chat.
    pub bot_chat: bool,
    /// The active bot id in a private chat, used to locate its workspace.
    pub bot: Option<String>,
    /// The active plain chat thread id on another device, used to find its working directory.
    pub thread: Option<u64>,
    /// The currently open conversation thread id (local, remote, or bot chat).
    pub active_thread: Option<u64>,
    /// The turn row currently near the top of the conversation viewport.
    pub active_turn: Option<usize>,
}

/// Things a surface asks the host to do.
pub enum Request {
    /// Open a file (preview in Agent mode, or edit in Editor mode).
    OpenFile(PathBuf),
    /// Open a file directly in the CodeAny Editor window.
    OpenInEditor { machine: Option<String>, path: PathBuf },
    /// Open a URL in the browser surface.
    OpenUrl(String),
    /// Open a URL in the browser surface targeting `machine` (`None` = this device).
    OpenUrlOn { machine: Option<String>, url: String },
    /// Submit an interactive Generative UI payload back to an agent thread.
    SubmitToThread { thread_id: u64, text: String },
    /// Scroll the active conversation to a specific turn row.
    JumpToTurn { thread_id: u64, turn_ix: usize },
}

/// The host side of an extension: how a surface reaches the rest of the app.
#[derive(Clone)]
pub struct Host(Rc<dyn Fn(Request, &mut Window, &mut App)>);

impl Host {
    pub fn new(handler: impl Fn(Request, &mut Window, &mut App) + 'static) -> Self {
        Self(Rc::new(handler))
    }

    pub fn request(&self, request: Request, window: &mut Window, cx: &mut App) {
        (self.0)(request, window, cx)
    }
}

pub struct Manifest {
    pub id: &'static str,
    pub name: &'static str,
    pub icon: IconName,
    /// The key that opens it from the surface picker.
    pub key: char,
}

/// A surface extension.
pub trait Extension {
    fn manifest(&self) -> &Manifest;

    /// Why the surface cannot open in this context, if it cannot.
    fn unavailable(&self, _ctx: &SurfaceContext) -> Option<&'static str> {
        None
    }

    /// Whether opening it again adds another (terminals), rather than
    /// showing the one already open.
    fn multiple(&self) -> bool {
        false
    }

    /// Whether the extension appears in the surface launcher and "+" menu.
    fn listed(&self) -> bool {
        true
    }

    fn build(&self, ctx: &SurfaceContext, host: Host, window: &mut Window, cx: &mut App) -> Box<dyn Surface>;
}

/// A surface's view, as the host drives it.
pub trait SurfaceView: Render {
    /// The project or repository changed.
    fn set_context(&mut self, _ctx: &SurfaceContext, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Shown or hidden (another tab, or the panel closed). Native views such
    /// as the browser hide themselves, since they draw above the app.
    fn set_active(&mut self, _active: bool, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Covered by a GPUI popover, menu, or overlay in the window. Native views
    /// hide themselves while occluded since OS subviews draw above GPUI layers.
    fn set_occluded(&mut self, _occluded: bool, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Something on disk may have changed, e.g. after an agent's turn.
    fn refresh(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Called when the user asks to open a URL.
    fn open_url(&mut self, _url: &str, _window: &mut Window, _cx: &mut Context<Self>) {}

    /// Called when the user asks to reveal/open a directory in the Files surface.
    fn open_directory(
        &mut self,
        _machine: Option<String>,
        _dir: &std::path::Path,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    /// Whether this surface is previewing `(machine, path)`.
    fn matches_file(&self, _machine: &Option<String>, _path: &std::path::Path) -> bool {
        false
    }

    /// Save pending edits in this surface (e.g. `⌘S` in Preview Source mode).
    fn save(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        false
    }
}

/// An open surface, type-erased for the host.
pub trait Surface {
    fn view(&self) -> AnyView;
    fn set_context(&self, ctx: &SurfaceContext, window: &mut Window, cx: &mut App);
    fn set_active(&self, active: bool, window: &mut Window, cx: &mut App);
    fn set_occluded(&self, occluded: bool, window: &mut Window, cx: &mut App);
    fn refresh(&self, window: &mut Window, cx: &mut App);
    fn open_url(&self, url: &str, window: &mut Window, cx: &mut App);
    fn open_directory(&self, machine: Option<String>, dir: &std::path::Path, window: &mut Window, cx: &mut App);
    fn matches_file(&self, machine: &Option<String>, path: &std::path::Path, cx: &App) -> bool;
    fn save(&self, window: &mut Window, cx: &mut App) -> bool;
}

impl<V: SurfaceView> Surface for Entity<V> {
    fn view(&self) -> AnyView {
        self.clone().into()
    }

    fn set_context(&self, ctx: &SurfaceContext, window: &mut Window, cx: &mut App) {
        self.update(cx, |view, cx| view.set_context(ctx, window, cx));
    }

    fn set_active(&self, active: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |view, cx| view.set_active(active, window, cx));
    }

    fn set_occluded(&self, occluded: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |view, cx| view.set_occluded(occluded, window, cx));
    }

    fn refresh(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |view, cx| view.refresh(window, cx));
    }

    fn open_url(&self, url: &str, window: &mut Window, cx: &mut App) {
        self.update(cx, |view, cx| view.open_url(url, window, cx));
    }

    fn open_directory(&self, machine: Option<String>, dir: &std::path::Path, window: &mut Window, cx: &mut App) {
        self.update(cx, |view, cx| view.open_directory(machine, dir, window, cx));
    }

    fn matches_file(&self, machine: &Option<String>, path: &std::path::Path, cx: &App) -> bool {
        self.read(cx).matches_file(machine, path)
    }

    fn save(&self, window: &mut Window, cx: &mut App) -> bool {
        self.update(cx, |view, cx| view.save(window, cx))
    }
}

/// The built-in extensions, in picker order.
pub fn builtin() -> Vec<Rc<dyn Extension>> {
    vec![
        Rc::new(browser::Browser::default()),
        Rc::new(terminal::TerminalExt::default()),
        Rc::new(files::Files::default()),
        Rc::new(thread_map::ThreadMapExt::default()),
        Rc::new(preview::PreviewExt::default()),
        Rc::new(generative_ui::GenerativeUiExt::default()),
        #[cfg(feature = "artifacts")]
        Rc::new(artifacts::Artifacts),
        Rc::new(diff::Diff::default()),
        Rc::new(pull_request::PullRequest::default()),
        // iOS simulators: Xcode is macOS only.
        #[cfg(target_os = "macos")]
        Rc::new(device::Device::default()),
    ]
}

/// The user's login-shell PATH, so CLIs installed outside the system dirs
/// (gh, adb) are found when the app is launched from Finder.
pub(crate) fn shell_path() -> std::ffi::OsString {
    agl::shellenv::path_var()
}

/// A placeholder for a surface with nothing to show yet.
pub(crate) fn empty_state(text: impl Into<SharedString>, cx: &App) -> Div {
    use gpui_kit::component::ActiveTheme as _;
    div()
        .size_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .px_6()
        .child(
            div()
                .w_full()
                .max_w(px(440.))
                .min_w_0()
                .overflow_hidden()
                .text_size(TEXT)
                .text_color(cx.theme().muted_foreground)
                .text_center()
                .child(text.into()),
        )
}
