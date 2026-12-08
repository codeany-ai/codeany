//! An embedded terminal: `alacritty_terminal` runs the PTY and parses escape
//! sequences, and this view paints the visible grid in fixed-width cells.
//!
//! The shell runs on this machine, or on another device: then its PTY is
//! over there ([`crate::pty_host`]) and only its bytes travel.

use std::{
    borrow::Cow,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use alacritty_terminal::{
    event::{Event as TermEvent, EventListener, Notify, OnResize, WindowSize},
    event_loop::{EventLoop, Msg, Notifier},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point as GridPoint, Side},
    selection::{Selection, SelectionType},
    sync::FairMutex,
    term::{
        self, Term, TermMode,
        cell::Flags,
        color::Colors,
    },
    tty,
    vte::ansi::{Color as AnsiColor, CursorShape, NamedColor, Processor, Rgb},
};
use anyhow::Context as _;
use futures::{FutureExt as _, SinkExt as _, StreamExt as _, channel::mpsc};
use smallvec::SmallVec;
use tokio_tungstenite::tungstenite::Message;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

const PADDING_X: f32 = 12.;
const PADDING_TOP: f32 = 4.;
const PADDING_BOTTOM: f32 = 8.;

fn terminal_font_size(mono_font_size: Pixels) -> Pixels {
    // Monospace faces (e.g. Menlo) read noticeably larger than UI sans-serif at
    // the same point size; ~0.88x keeps terminal text crisp and balanced
    // (12.5 px at the default 14 px UI size, matching Rex).
    let scaled = (f32::from(mono_font_size) * 0.88 * 2.0).round() / 2.0;
    px(scaled.clamp(10.5, 18.0))
}

fn line_height(font_size: Pixels) -> Pixels {
    px((f32::from(font_size) * 1.35).ceil())
}

actions!(terminal, [Copy, Paste, SendTab, SendShiftTab, Clear]);

pub fn init(cx: &mut App) {
    // Copy, paste and clear are bound in `keymap`, so they can be changed.
    cx.bind_keys([
        // The window root binds tab for focus navigation; keep it for the shell.
        KeyBinding::new("tab", SendTab, Some("Terminal")),
        KeyBinding::new("shift-tab", SendShiftTab, Some("Terminal")),
    ]);
}

/// The default shell's name, the tab title until the shell sets one.
fn shell_name() -> String {
    if cfg!(windows) {
        return "PowerShell".into();
    }
    std::env::var("SHELL")
        .ok()
        .and_then(|shell| std::path::Path::new(&shell).file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "sh".into())
}

#[derive(Clone)]
struct Listener {
    tx: mpsc::UnboundedSender<TermEvent>,
    wakeup_pending: Arc<AtomicBool>,
}

impl Listener {
    fn new(tx: mpsc::UnboundedSender<TermEvent>) -> Self {
        Self {
            tx,
            wakeup_pending: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        if matches!(event, TermEvent::Wakeup) {
            if self.wakeup_pending.swap(true, Ordering::AcqRel) {
                return;
            }
        }
        self.tx.unbounded_send(event).ok();
    }
}

#[derive(Clone, Copy, PartialEq)]
struct TermSize {
    columns: usize,
    lines: usize,
    cell_width: Pixels,
    cell_height: Pixels,
}

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.columns
    }
}

impl TermSize {
    fn window_size(&self) -> WindowSize {
        WindowSize {
            num_lines: self.lines as u16,
            num_cols: self.columns as u16,
            cell_width: f32::from(self.cell_width) as u16,
            cell_height: f32::from(self.cell_height) as u16,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct TermThemeColors {
    dark: bool,
    fg: Hsla,
    bg: Hsla,
    cursor: Hsla,
}

impl TermThemeColors {
    fn from_theme(theme: &gpui_kit::component::Theme) -> Self {
        Self {
            dark: theme.is_dark(),
            fg: theme.foreground,
            bg: theme.background,
            cursor: theme.caret,
        }
    }
}

struct VisibleBgSpan {
    row: usize,
    start_col: usize,
    width_in_cells: f32,
    color: Hsla,
}

struct VisibleSegment {
    row: usize,
    start_col: usize,
    /// `Some(width_in_cells)` for wide / combining cells painted centered in their
    /// cell box; `None` for contiguous single-width runs shaped in one call with
    /// `force_width = Some(cell_width)` (which hits GPUI's LineLayoutCache).
    single_cell_width: Option<f32>,
    text: SharedString,
    runs: SmallVec<[TextRun; 4]>,
}

/// A detected clickable URL/hyperlink under the mouse cursor in the terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TerminalLinkMatch {
    /// Normalized `http://` or `https://` URL ready to open.
    url: String,
    /// Visible viewport cell ranges `(row, start_col, end_col_exclusive)` covered
    /// by the link (may span multiple rows for wrapped lines).
    spans: Vec<(usize, usize, usize)>,
}

impl TerminalLinkMatch {
    fn contains_cell(&self, row: usize, col: usize) -> bool {
        self.spans
            .iter()
            .any(|&(r, start, end)| r == row && col >= start && col < end)
    }
}

/// What the view tells a shell on another device.
enum RemoteMsg {
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

/// Where the shell is.
enum Link {
    Local(Notifier),
    Remote(tokio::sync::mpsc::UnboundedSender<RemoteMsg>),
}

pub struct TerminalView {
    term: Arc<FairMutex<Term<Listener>>>,
    link: Link,
    machine: Option<String>,
    size: TermSize,
    bounds: Bounds<Pixels>,
    bounds_measured: bool,
    theme_colors: TermThemeColors,
    title: SharedString,
    exited: bool,
    reconnecting: bool,
    selecting: bool,
    /// Mouse button currently pressed and forwarded to the PTY under `TermMode::MOUSE_MODE`.
    mouse_reported_button: Option<MouseButton>,
    /// Last 0-based viewport `(col, row)` reported to the PTY for drag/motion deduplication.
    last_mouse_cell: Option<(usize, usize)>,
    /// Last mouse position inside the terminal bounds (for refreshing hovered links on scroll/output).
    last_hover_position: Option<Point<Pixels>>,
    /// Last 0-based viewport `(col, row)` inspected for terminal links.
    last_hover_cell: Option<(usize, usize)>,
    /// Currently hovered URL/hyperlink in the visible terminal grid.
    hovered_link: Option<TerminalLinkMatch>,
    /// Whether the platform link-open modifier (`⌘` on macOS, `Ctrl` elsewhere) is currently held.
    link_modifier_down: bool,
    /// Link armed on `Cmd`/`Ctrl` + left mouse down, triggered on mouse up if not dragged away.
    pending_link_click: Option<(String, Point<Pixels>)>,
    /// Fractional scroll remainders (in cell units) so smooth trackpad scrolls
    /// accumulate across events instead of rounding small deltas to zero.
    scroll_remainder_x: f32,
    scroll_remainder_y: f32,
    /// Active IME composition text (preedit), rendered inline at the cursor.
    marked_text: String,
    /// Selected sub-range within `marked_text` in UTF-16 code units.
    marked_selected_range: Option<std::ops::Range<usize>>,
    focus_handle: FocusHandle,
    _events_task: Task<()>,
}

/// A command line for `machine`'s shell (PowerShell on Windows, `sh` elsewhere)
/// that starts `program` with `args`, and `env` set for it alone.
pub(crate) fn shell_command_for(
    machine: Option<&str>,
    program: &str,
    args: &[&str],
    env: &[(String, String)],
) -> String {
    let is_windows = match machine {
        None => cfg!(windows),
        Some(_) => program.contains('\\') || program.as_bytes().get(1) == Some(&b':'),
    };
    let quote = |s: &str| {
        if is_windows {
            format!("'{}'", s.replace('\'', "''"))
        } else {
            format!("'{}'", s.replace('\'', r"'\''"))
        }
    };
    let mut line = String::new();
    for (name, value) in env {
        if is_windows {
            line.push_str(&format!("$env:{name}={}; ", quote(value)));
        } else {
            line.push_str(&format!("{name}={} ", quote(value)));
        }
    }
    if is_windows {
        line.push_str("& ");
    }
    line.push_str(&quote(program));
    for arg in args {
        line.push(' ');
        line.push_str(arg);
    }
    line
}

/// The shell or command ended; `success` is its exit status, when known.
pub struct TerminalExited {
    pub success: Option<bool>,
}

/// The shell updated its terminal title (OSC 0/2).
pub struct TerminalTitleChanged(pub SharedString);

/// Structured metadata update from a persistent multiplexer session
/// (detected agent, explicit status pill, title, activity).
pub struct TerminalMetaChanged(pub crate::pty_host::MuxMeta);

/// The user clicked a URL/hyperlink in the terminal output.
pub struct TerminalOpenUrl {
    /// The device the terminal runs on (`None` = this device).
    pub machine: Option<String>,
    /// Normalized `http://` or `https://` URL.
    pub url: String,
}

impl EventEmitter<TerminalExited> for TerminalView {}
impl EventEmitter<TerminalTitleChanged> for TerminalView {}
impl EventEmitter<TerminalMetaChanged> for TerminalView {}
impl EventEmitter<TerminalOpenUrl> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalView {
    pub fn new(cwd: Option<PathBuf>, cx: &mut App) -> anyhow::Result<Entity<Self>> {
        Self::local(cwd, None, Vec::new(), cx)
    }

    pub(crate) fn installer(command: String, cx: &mut App) -> anyhow::Result<Entity<Self>> {
        #[cfg(windows)]
        let shell = tty::Shell::new("powershell.exe".into(), vec!["-NoProfile".into(), "-Command".into(), command]);
        #[cfg(not(windows))]
        let shell = tty::Shell::new("/bin/sh".into(), vec!["-c".into(), command]);
        Self::local(Some(crate::paths::home()), Some(shell), Vec::new(), cx)
    }

    /// Run a one-shot install/update/uninstall command on `machine` (`None` = this device),
    /// emitting [`TerminalExited`] with the command's exit status when it finishes.
    pub(crate) fn installer_on(
        machine: Option<String>,
        command: String,
        cx: &mut App,
    ) -> anyhow::Result<Entity<Self>> {
        let Some(machine) = machine else {
            return Self::installer(command, cx);
        };
        if let Some((program, args, env)) = crate::ssh::shell_with_command(&machine, &command, false) {
            return Self::local_with_machine(
                Some(machine),
                None,
                Some(tty::Shell::new(program, args)),
                env,
                cx,
            );
        }
        Ok(Self::remote_with_command(machine, None, None, None, Some((command, false)), cx))
    }

    /// Open an interactive shell on `machine`, optionally running `command` immediately
    /// while keeping the shell open for follow-up commands.
    pub(crate) fn remote_interactive(
        machine: String,
        command: Option<String>,
        cx: &mut App,
    ) -> Entity<Self> {
        if let Some(cmd) = command.as_deref() {
            if let Some((program, args, env)) = crate::ssh::shell_with_command(&machine, cmd, true) {
                if let Ok(view) = Self::local_with_machine(
                    Some(machine.clone()),
                    None,
                    Some(tty::Shell::new(program, args)),
                    env,
                    cx,
                ) {
                    return view;
                }
            }
            return Self::remote_with_command(machine, None, None, None, Some((cmd.to_string(), true)), cx);
        }
        Self::remote(machine, None, None, None, cx)
    }

    fn local(cwd: Option<PathBuf>, shell: Option<tty::Shell>, extra_env: Vec<(String, String)>, cx: &mut App) -> anyhow::Result<Entity<Self>> {
        Self::local_with_machine(None, cwd, shell, extra_env, cx)
    }

    fn local_with_machine(
        machine: Option<String>,
        cwd: Option<PathBuf>,
        shell: Option<tty::Shell>,
        extra_env: Vec<(String, String)>,
        cx: &mut App,
    ) -> anyhow::Result<Entity<Self>> {
        let size = TermSize {
            columns: 80,
            lines: 24,
            cell_width: px(7.5),
            cell_height: line_height(terminal_font_size(cx.theme().mono_font_size)),
        };
        let (tx, rx) = mpsc::unbounded();
        let listener = Listener::new(tx);
        let wakeup_pending = listener.wakeup_pending.clone();

        let config = term::Config {
            scrolling_history: 10_000,
            ..Default::default()
        };
        let term = Arc::new(FairMutex::new(Term::new(config, &size, listener.clone())));

        let mut env = std::collections::HashMap::new();
        env.insert("TERM".to_string(), "xterm-256color".to_string());
        env.insert("COLORTERM".to_string(), "truecolor".to_string());
        env.insert("TERM_PROGRAM".to_string(), "codeany".to_string());
        env.extend(extra_env);
        let installing = shell.is_some();
        if installing {
            env.insert("PATH".to_string(), crate::surfaces::shell_path().to_string_lossy().into_owned());
        }
        let options = tty::Options {
            shell,
            working_directory: cwd,
            drain_on_exit: installing,
            env,
            // Windows only: quote the shell's arguments, as Alacritty does by default.
            #[cfg(windows)]
            escape_args: true,
        };
        let pty = tty::new(&options, size.window_size(), 0)?;
        let event_loop = EventLoop::new(term.clone(), listener, pty, installing, false)?;
        let notifier = Notifier(event_loop.channel());
        event_loop.spawn();

        Ok(Self::build(term, Link::Local(notifier), machine, size, rx, wakeup_pending, cx))
    }

    /// A shell in `cwd` (or `bot`'s workspace / plain chat `thread`'s folder
    /// when `cwd` is `None`) on another device. It opens at once and says so in
    /// the terminal when that device cannot be reached.
    pub fn remote(
        machine: String,
        cwd: Option<PathBuf>,
        bot: Option<String>,
        thread: Option<u64>,
        cx: &mut App,
    ) -> Entity<Self> {
        // A server reached over SSH: its shell is `ssh` itself, run here.
        if let Some((program, args, env)) = crate::ssh::shell(&machine, cwd.as_deref(), bot.as_deref(), thread) {
            if let Ok(view) = Self::local_with_machine(Some(machine.clone()), None, Some(tty::Shell::new(program, args)), env, cx) {
                return view;
            }
        }
        Self::remote_with_command(machine, cwd, bot, thread, None, cx)
    }

    fn remote_with_command(
        machine: String,
        cwd: Option<PathBuf>,
        bot: Option<String>,
        thread: Option<u64>,
        command: Option<(String, bool)>,
        cx: &mut App,
    ) -> Entity<Self> {
        let size = TermSize {
            columns: 80,
            lines: 24,
            cell_width: px(7.5),
            cell_height: line_height(terminal_font_size(cx.theme().mono_font_size)),
        };
        let (tx, rx) = mpsc::unbounded();
        let (exit_tx, exit_rx) = mpsc::unbounded();
        let listener = Listener::new(tx);
        let wakeup_pending = listener.wakeup_pending.clone();
        let config = term::Config {
            scrolling_history: 10_000,
            ..Default::default()
        };
        let term = Arc::new(FairMutex::new(Term::new(config, &size, listener.clone())));
        let (to_remote, from_view) = tokio::sync::mpsc::unbounded_channel();
        let device = crate::remote::name_of(&machine);
        let view_machine = Some(machine.clone());
        let chat = thread.filter(|_| cwd.is_none() && bot.is_none()).map(|id| (machine.clone(), id));
        let resolve_cwd = async move {
            let Some((machine, id)) = chat else { return Ok(cwd) };
            // Use the same directory as the agent and the existing PTY open message.
            let reply = crate::agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE)
                .call("threads.dir", serde_json::json!({ "id": id }))
                .await?;
            let path = reply["path"].as_str().filter(|p| !p.is_empty()).context("The device did not return the chat directory")?;
            Ok(Some(PathBuf::from(path)))
        };
        let connect = async move { crate::agl_bridge::open(Some(&machine), crate::pty_host::SERVICE).await };
        crate::agl_bridge::runtime().spawn(run_remote(
            connect,
            device,
            resolve_cwd,
            bot,
            command,
            size,
            term.clone(),
            listener,
            Some(exit_tx),
            from_view,
        ));
        Self::build_with_channels(term, Link::Remote(to_remote), view_machine, size, rx, wakeup_pending, None, Some(exit_rx), None, cx)
    }

    /// Attach to (or create) a persistent multiplexer session on this device
    /// (`machine == None`) or another device (`machine == Some(...)`). Closing
    /// this view detaches cleanly while the shell and any coding agents keep
    /// running in the background daemon.
    pub fn mux(
        machine: Option<String>,
        session_id: String,
        cwd: Option<PathBuf>,
        restart: bool,
        cx: &mut App,
    ) -> anyhow::Result<Entity<Self>> {
        #[cfg(not(unix))]
        if machine.is_none() {
            return Self::new(cwd, cx);
        }

        let size = TermSize {
            columns: 80,
            lines: 24,
            cell_width: px(7.5),
            cell_height: line_height(terminal_font_size(cx.theme().mono_font_size)),
        };
        let (tx, rx) = mpsc::unbounded();
        let (meta_tx, meta_rx) = mpsc::unbounded();
        let (reconnecting_tx, reconnecting_rx) = mpsc::unbounded();
        let listener = Listener::new(tx);
        let wakeup_pending = listener.wakeup_pending.clone();
        let config = term::Config {
            scrolling_history: 10_000,
            ..Default::default()
        };
        let term = Arc::new(FairMutex::new(Term::new(config, &size, listener.clone())));
        let (to_remote, from_view) = tokio::sync::mpsc::unbounded_channel();
        let device = machine
            .as_deref()
            .map(crate::remote::name_of)
            .unwrap_or_else(crate::remote::this_name);
        let view_machine = machine.clone();
        crate::agl_bridge::runtime().spawn(run_mux(
            machine,
            device,
            session_id,
            cwd,
            restart,
            size,
            term.clone(),
            listener,
            meta_tx,
            reconnecting_tx,
            from_view,
        ));
        Ok(Self::build_with_channels(
            term,
            Link::Remote(to_remote),
            view_machine,
            size,
            rx,
            wakeup_pending,
            Some(meta_rx),
            None,
            Some(reconnecting_rx),
            cx,
        ))
    }

    fn build(
        term: Arc<FairMutex<Term<Listener>>>,
        link: Link,
        machine: Option<String>,
        size: TermSize,
        rx: mpsc::UnboundedReceiver<TermEvent>,
        wakeup_pending: Arc<AtomicBool>,
        cx: &mut App,
    ) -> Entity<Self> {
        Self::build_with_channels(term, link, machine, size, rx, wakeup_pending, None, None, None, cx)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_with_channels(
        term: Arc<FairMutex<Term<Listener>>>,
        link: Link,
        machine: Option<String>,
        size: TermSize,
        mut rx: mpsc::UnboundedReceiver<TermEvent>,
        wakeup_pending: Arc<AtomicBool>,
        meta_rx: Option<mpsc::UnboundedReceiver<crate::pty_host::MuxMeta>>,
        remote_exit_rx: Option<mpsc::UnboundedReceiver<Option<bool>>>,
        reconnecting_rx: Option<mpsc::UnboundedReceiver<bool>>,
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|cx| {
            if let Some(mut remote_exit_rx) = remote_exit_rx {
                cx.spawn(async move |this, cx| {
                    if let Some(success) = remote_exit_rx.next().await {
                        let _ = this.update(cx, |this: &mut Self, cx| {
                            if !this.exited {
                                this.exited = true;
                                this.reconnecting = false;
                                cx.emit(TerminalExited { success });
                                cx.notify();
                            }
                        });
                    }
                })
                .detach();
            }
            if let Some(mut reconnecting_rx) = reconnecting_rx {
                cx.spawn(async move |this, cx| {
                    while let Some(mut reconnecting) = reconnecting_rx.next().await {
                        while let Ok(newer) = reconnecting_rx.try_recv() {
                            reconnecting = newer;
                        }
                        if this
                            .update(cx, |this: &mut Self, cx| {
                                if this.reconnecting != reconnecting {
                                    this.reconnecting = reconnecting;
                                    cx.notify();
                                }
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();
            }
            if let Some(mut meta_rx) = meta_rx {
                cx.spawn(async move |this, cx| {
                    while let Some(mut meta) = meta_rx.next().await {
                        while let Ok(newer) = meta_rx.try_recv() {
                            meta = newer;
                        }
                        if this
                            .update(cx, |this: &mut Self, cx| {
                                if let Some(title) = meta.title.as_deref().filter(|t| !t.is_empty()) {
                                    let next: SharedString = title.to_string().into();
                                    if this.title != next {
                                        this.title = next.clone();
                                        cx.emit(TerminalTitleChanged(next));
                                    }
                                }
                                cx.emit(TerminalMetaChanged(meta));
                                cx.notify();
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();
            }

            let events_task = cx.spawn(async move |this, cx| {
                // Target ~120fps frame pacing during rapid output bursts while
                // keeping single keystrokes and sparse output at 0ms latency.
                const FRAME_BUDGET: Duration = Duration::from_millis(8);
                let mut last_notify = Instant::now() - FRAME_BUDGET;

                while let Some(event) = rx.next().await {
                    let mut events = vec![event];
                    while let Ok(event) = rx.try_recv() {
                        events.push(event);
                    }
                    // If we already painted within the current frame window and
                    // this batch only contains visual wakeups, wait out the rest
                    // of the 8ms frame budget so fast agent/build streams stay silky
                    // smooth instead of starving input and drag events.
                    let only_wakeups = events.iter().all(|e| matches!(e, TermEvent::Wakeup));
                    let elapsed = last_notify.elapsed();
                    if only_wakeups && elapsed < FRAME_BUDGET {
                        cx.background_executor()
                            .timer(FRAME_BUDGET - elapsed)
                            .await;
                        while let Ok(event) = rx.try_recv() {
                            events.push(event);
                        }
                    }
                    wakeup_pending.store(false, Ordering::Release);
                    last_notify = Instant::now();
                    let result = this.update(cx, |this: &mut Self, cx| {
                        for event in events {
                            this.handle_event(event, cx);
                        }
                        this.refresh_hovered_link_if_needed();
                        cx.notify();
                    });
                    if result.is_err() {
                        break;
                    }
                }
            });

            Self {
                term,
                link,
                machine,
                size,
                bounds: Bounds::default(),
                bounds_measured: false,
                theme_colors: TermThemeColors::from_theme(cx.theme()),
                title: shell_name().into(),
                exited: false,
                reconnecting: false,
                selecting: false,
                mouse_reported_button: None,
                last_mouse_cell: None,
                last_hover_position: None,
                last_hover_cell: None,
                hovered_link: None,
                link_modifier_down: false,
                pending_link_click: None,
                scroll_remainder_x: 0.0,
                scroll_remainder_y: 0.0,
                marked_text: String::new(),
                marked_selected_range: None,
                focus_handle: cx.focus_handle(),
                _events_task: events_task,
            }
        })
    }

    pub fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn handle_event(&mut self, event: TermEvent, cx: &mut Context<Self>) {
        match event {
            TermEvent::Title(title) => {
                let next: SharedString = title.into();
                if self.title != next {
                    self.title = next.clone();
                    cx.emit(TerminalTitleChanged(next));
                }
            }
            TermEvent::ResetTitle => {
                let next: SharedString = shell_name().into();
                if self.title != next {
                    self.title = next.clone();
                    cx.emit(TerminalTitleChanged(next));
                }
            }
            TermEvent::PtyWrite(text) => self.write(text.into_bytes()),
            TermEvent::ClipboardStore(_, text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text))
            }
            TermEvent::ClipboardLoad(_, format) => {
                let text = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .unwrap_or_default();
                self.write(format(&text).into_bytes());
            }
            TermEvent::ColorRequest(index, format) => {
                let color = self
                    .term
                    .lock()
                    .colors()[index]
                    .unwrap_or_else(|| default_rgb(index, self.theme_colors));
                self.write(format(color).into_bytes());
            }
            TermEvent::TextAreaSizeRequest(format) => {
                self.write(format(self.size.window_size()).into_bytes());
            }
            // The child's status comes before `Exit`.
            TermEvent::ChildExit(status) if !self.exited => {
                self.exited = true;
                self.reconnecting = false;
                cx.emit(TerminalExited { success: Some(status.success()) });
            }
            TermEvent::Exit if !self.exited => {
                self.exited = true;
                self.reconnecting = false;
                cx.emit(TerminalExited { success: None });
            }
            _ => {}
        }
    }

    fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        match &self.link {
            Link::Local(notifier) => notifier.notify(bytes),
            Link::Remote(remote) => {
                let _ = remote.send(RemoteMsg::Input(bytes.into().into_owned()));
            }
        }
    }

    /// Type a command into the shell and run it, as if typed.
    pub(crate) fn run_command(&mut self, command: &str) {
        self.input(format!("{command}\r").into_bytes());
    }

    fn input(&mut self, bytes: impl Into<Cow<'static, [u8]>>) {
        let mut term = self.term.lock();
        term.scroll_display(Scroll::Bottom);
        term.selection = None;
        drop(term);
        self.write(bytes);
    }

    fn set_bounds(&mut self, bounds: Bounds<Pixels>, cell_width: Pixels, cell_height: Pixels, cx: &mut Context<Self>) {
        // Ignore unlaid-out / hidden zero-size frames so we never shrink a live
        // PTY down to 2x1 before the pane is measured.
        if bounds.size.width <= px(1.) || bounds.size.height <= px(1.) {
            return;
        }
        self.bounds = bounds;
        let columns = ((bounds.size.width / cell_width).floor() as usize).max(2);
        let lines = ((bounds.size.height / cell_height).floor() as usize).max(1);
        let size = TermSize {
            columns,
            lines,
            cell_width,
            cell_height,
        };
        let first_measure = !self.bounds_measured;
        self.bounds_measured = true;
        if size != self.size || first_measure {
            self.size = size;
            self.term.lock().resize(size);
            match &mut self.link {
                Link::Local(notifier) => notifier.on_resize(size.window_size()),
                Link::Remote(remote) => {
                    let _ = remote.send(RemoteMsg::Resize { cols: columns as u16, rows: lines as u16 });
                }
            }
            cx.notify();
        }
    }

    fn viewport_cell(&self, position: Point<Pixels>) -> (usize, usize) {
        let local = position - self.bounds.origin;
        let cell_w = f32::from(self.size.cell_width).max(1.0);
        let cell_h = f32::from(self.size.cell_height).max(1.0);
        let col = ((f32::from(local.x).max(0.) / cell_w) as usize)
            .min(self.size.columns.saturating_sub(1));
        let row = ((f32::from(local.y).max(0.) / cell_h) as usize)
            .min(self.size.lines.saturating_sub(1));
        (col, row)
    }

    fn grid_point(&self, position: Point<Pixels>) -> (GridPoint, Side) {
        let local = position - self.bounds.origin;
        let x = f32::from(local.x).max(0.) / f32::from(self.size.cell_width);
        let row = (local.y.max(px(0.)) / self.size.cell_height) as usize;
        let col = (x as usize).min(self.size.columns.saturating_sub(1));
        let side = if x.fract() < 0.5 { Side::Left } else { Side::Right };
        let offset = self.term.lock().grid().display_offset() as i32;
        let line = row.min(self.size.lines.saturating_sub(1)) as i32 - offset;
        (GridPoint::new(Line(line), Column(col)), side)
    }

    fn link_at_position(&self, position: Point<Pixels>) -> Option<TerminalLinkMatch> {
        if !self.bounds_measured || !self.bounds.contains(&position) {
            return None;
        }
        let (col, row) = self.viewport_cell(position);
        let term = self.term.lock();
        let offset = term.grid().display_offset() as i32;
        let point = GridPoint::new(Line(row as i32 - offset), Column(col));
        detect_link_in_term(&term, self.size, point)
    }

    fn refresh_hovered_link_if_needed(&mut self) {
        if let Some(pos) = self.last_hover_position
            && (self.hovered_link.is_some() || self.link_modifier_down)
        {
            self.last_hover_cell = Some(self.viewport_cell(pos));
            self.hovered_link = self.link_at_position(pos);
        } else if self.last_hover_position.is_none() {
            self.last_hover_cell = None;
            self.hovered_link = None;
        }
    }

    fn update_hovered_link(&mut self, position: Point<Pixels>, modifiers: &Modifiers) -> bool {
        let mod_active = link_modifier_active(modifiers);
        let mod_changed = self.link_modifier_down != mod_active;
        self.link_modifier_down = mod_active;

        if !self.bounds_measured || !self.bounds.contains(&position) {
            let had_link = self.hovered_link.is_some();
            self.last_hover_position = None;
            self.last_hover_cell = None;
            self.hovered_link = None;
            return had_link || mod_changed;
        }

        self.last_hover_position = Some(position);
        let cell = self.viewport_cell(position);
        if self.last_hover_cell == Some(cell) {
            return mod_changed && self.hovered_link.is_some();
        }
        self.last_hover_cell = Some(cell);
        let next = self.link_at_position(position);
        let changed = self.hovered_link != next;
        self.hovered_link = next;
        changed || (mod_changed && self.hovered_link.is_some())
    }

    fn on_hover(&mut self, hovered: &bool, _: &mut Window, cx: &mut Context<Self>) {
        if !hovered {
            let had = self.hovered_link.is_some();
            self.last_hover_position = None;
            self.last_hover_cell = None;
            self.hovered_link = None;
            if had {
                cx.notify();
            }
        }
    }

    fn on_modifiers_changed(&mut self, event: &ModifiersChangedEvent, _: &mut Window, cx: &mut Context<Self>) {
        let mod_active = link_modifier_active(&event.modifiers);
        if self.link_modifier_down != mod_active {
            self.link_modifier_down = mod_active;
            if let Some(pos) = self.last_hover_position {
                self.last_hover_cell = Some(self.viewport_cell(pos));
                self.hovered_link = self.link_at_position(pos);
            }
            if self.hovered_link.is_some() {
                cx.notify();
            }
        }
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.link_modifier_down = link_modifier_active(&event.modifiers);
        if event.button == MouseButton::Left
            && event.click_count == 1
            && self.link_modifier_down
            && let Some(link) = self.link_at_position(event.position)
        {
            self.focus_handle.focus(window, cx);
            self.hovered_link = Some(link.clone());
            self.pending_link_click = Some((link.url, event.position));
            self.selecting = false;
            cx.stop_propagation();
            cx.notify();
            return;
        }
        self.pending_link_click = None;

        let mode = *self.term.lock().mode();
        if mode.intersects(TermMode::MOUSE_MODE) && !event.modifiers.shift {
            self.focus_handle.focus(window, cx);
            if let Some(btn) = mouse_button_code(event.button) {
                let cell = self.viewport_cell(event.position);
                if let Some(bytes) =
                    encode_mouse_report(mode, btn, cell.0, cell.1, true, &event.modifiers)
                {
                    self.term.lock().selection = None;
                    self.selecting = false;
                    self.mouse_reported_button = Some(event.button);
                    self.last_mouse_cell = Some(cell);
                    self.write(bytes);
                    cx.notify();
                }
            }
            return;
        }
        if event.button != MouseButton::Left {
            return;
        }
        self.focus_handle.focus(window, cx);
        let (point, side) = self.grid_point(event.position);
        let kind = match event.click_count {
            2 => SelectionType::Semantic,
            3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        self.term.lock().selection = Some(Selection::new(kind, point, side));
        self.selecting = true;
        cx.notify();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.pending_link_click.is_some() {
            return;
        }
        if self.selecting {
            if event.pressed_button != Some(MouseButton::Left) {
                return;
            }
            let (point, side) = self.grid_point(event.position);
            if let Some(selection) = self.term.lock().selection.as_mut() {
                selection.update(point, side);
            }
            cx.notify();
            return;
        }

        if event.pressed_button.is_none() && self.update_hovered_link(event.position, &event.modifiers) {
            cx.notify();
        }

        let mode = *self.term.lock().mode();
        if !mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) {
            return;
        }
        if let Some(reported) = self.mouse_reported_button {
            if event.pressed_button == Some(reported) {
                if let Some(btn) = mouse_button_code(reported) {
                    let cell = self.viewport_cell(event.position);
                    if self.last_mouse_cell != Some(cell) {
                        self.last_mouse_cell = Some(cell);
                        if let Some(bytes) = encode_mouse_report(
                            mode,
                            btn + 32,
                            cell.0,
                            cell.1,
                            true,
                            &event.modifiers,
                        ) {
                            self.write(bytes);
                        }
                    }
                }
            }
        } else if event.pressed_button.is_none()
            && mode.contains(TermMode::MOUSE_MOTION)
            && !event.modifiers.shift
            && self.bounds.contains(&event.position)
        {
            let cell = self.viewport_cell(event.position);
            if self.last_mouse_cell != Some(cell) {
                self.last_mouse_cell = Some(cell);
                if let Some(bytes) =
                    encode_mouse_report(mode, 35, cell.0, cell.1, true, &event.modifiers)
                {
                    self.write(bytes);
                }
            }
        }
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.button == MouseButton::Left
            && let Some((url, down_pos)) = self.pending_link_click.take()
        {
            let dx = f32::from(event.position.x - down_pos.x).abs();
            let dy = f32::from(event.position.y - down_pos.y).abs();
            let still_on_link = (dx <= 6.0 && dy <= 6.0)
                || self
                    .link_at_position(event.position)
                    .is_some_and(|link| link.url == url);
            if still_on_link {
                cx.emit(TerminalOpenUrl {
                    machine: self.machine.clone(),
                    url,
                });
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if self.selecting && event.button == MouseButton::Left {
            self.selecting = false;
            let mut term = self.term.lock();
            if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
                term.selection = None;
            }
            cx.notify();
            return;
        }
        if self.mouse_reported_button == Some(event.button) {
            self.mouse_reported_button = None;
            self.last_mouse_cell = None;
            let mode = *self.term.lock().mode();
            if mode.intersects(TermMode::MOUSE_MODE) {
                if let Some(btn) = mouse_button_code(event.button) {
                    let cell = self.viewport_cell(event.position);
                    if let Some(bytes) =
                        encode_mouse_report(mode, btn, cell.0, cell.1, false, &event.modifiers)
                    {
                        self.write(bytes);
                    }
                }
            }
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if event.touch_phase == TouchPhase::Started {
            self.scroll_remainder_x = 0.0;
            self.scroll_remainder_y = 0.0;
        }

        let (step_x, step_y) = match event.delta {
            ScrollDelta::Lines(delta) => (delta.x, delta.y),
            ScrollDelta::Pixels(delta) => {
                let cell_w = f32::from(self.size.cell_width).max(1.0);
                let cell_h = f32::from(self.size.cell_height).max(1.0);
                (f32::from(delta.x) / cell_w, f32::from(delta.y) / cell_h)
            }
        };

        // Keep vertical trackpad swipes from emitting accidental horizontal wheel events.
        let (cols, lines) = if step_y.abs() >= step_x.abs() {
            if step_y != 0.0 {
                self.scroll_remainder_x = 0.0;
            }
            (0, accumulate_scroll_steps(&mut self.scroll_remainder_y, step_y))
        } else {
            self.scroll_remainder_y = 0.0;
            (accumulate_scroll_steps(&mut self.scroll_remainder_x, step_x), 0)
        };

        if matches!(event.touch_phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            self.scroll_remainder_x = 0.0;
            self.scroll_remainder_y = 0.0;
        }

        if lines == 0 && cols == 0 {
            return;
        }

        let cell = self.viewport_cell(event.position);
        let mut term = self.term.lock();
        let mode = *term.mode();
        match resolve_scroll_action(mode, lines, cols, cell, &event.modifiers) {
            ScrollAction::Write(bytes) => {
                drop(term);
                self.write(bytes);
            }
            ScrollAction::DisplayDelta(delta) => {
                term.scroll_display(Scroll::Delta(delta));
                drop(term);
                self.last_hover_cell = None;
                self.refresh_hovered_link_if_needed();
                cx.notify();
            }
            ScrollAction::None => {}
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.marked_text.is_empty() && !event.keystroke.modifiers.platform {
            return;
        }
        let mode = *self.term.lock().mode();
        let mods = &event.keystroke.modifiers;
        if !mode.contains(TermMode::ALT_SCREEN)
            && mods.shift
            && !mods.control
            && !mods.alt
            && !mods.platform
        {
            let scroll = match event.keystroke.key.as_str() {
                "pageup" => Some(Scroll::PageUp),
                "pagedown" => Some(Scroll::PageDown),
                "home" => Some(Scroll::Top),
                "end" => Some(Scroll::Bottom),
                _ => None,
            };
            if let Some(scroll) = scroll {
                self.term.lock().scroll_display(scroll);
                cx.stop_propagation();
                cx.notify();
                return;
            }
        }
        if let Some(bytes) = keystroke_to_bytes(&event.keystroke, mode) {
            self.input(bytes);
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.term.lock().selection_to_string() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        self.paste_clipboard_item(&item, cx);
    }

    fn paste_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let bracketed = self.term.lock().mode().contains(TermMode::BRACKETED_PASTE);
        let payload = if bracketed {
            format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', ""))
        } else {
            text.replace("\r\n", "\r").replace('\n', "\r")
        };
        self.input(payload.into_bytes());
    }

    fn paste_clipboard_item(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) {
        // Check for pasted images first (ignore any accompanying text flavor so
        // copying an image from Preview/WeChat/browsers does not paste a duplicate name).
        let images: Vec<Image> = item
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                ClipboardEntry::Image(img) => Some(img.clone()),
                _ => None,
            })
            .collect();
        if !images.is_empty() {
            let machine = self.machine.clone();
            cx.spawn(async move |this, cx| {
                let saved: Vec<PathBuf> = cx
                    .background_executor()
                    .spawn(async move {
                        images
                            .iter()
                            .filter_map(crate::threads::save_pasted_image)
                            .collect()
                    })
                    .await;
                if saved.is_empty() {
                    return;
                }
                deliver_pasted_paths(this, machine, saved, cx).await;
            })
            .detach();
            return;
        }

        // Next, files/images copied in Finder: deliver their full paths (uploading
        // them first if this terminal is on a remote device or SSH server).
        let external_paths: Vec<PathBuf> = item
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                ClipboardEntry::ExternalPaths(paths) => Some(paths.paths().iter().cloned()),
                _ => None,
            })
            .flatten()
            .collect();
        if !external_paths.is_empty() {
            self.paste_paths(external_paths, cx);
            return;
        }

        if let Some(text) = item.text() {
            self.paste_text(&text);
            cx.notify();
        }
    }

    fn paste_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let Some(machine) = self.machine.clone() else {
            let formatted = format_pasted_paths(&paths);
            self.paste_text(&formatted);
            cx.notify();
            return;
        };
        cx.spawn(async move |this, cx| {
            deliver_pasted_paths(this, Some(machine), paths, cx).await;
        })
        .detach();
    }

    fn on_drop_paths(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
        self.paste_paths(paths.paths().to_vec(), cx);
    }

    fn cursor_grid_position(&self) -> (usize, usize) {
        let term = self.term.lock();
        let content = term.renderable_content();
        let offset = content.display_offset as i32;
        let row = (content.cursor.point.line.0 + offset)
            .clamp(0, self.size.lines.saturating_sub(1) as i32) as usize;
        let col = content.cursor.point.column.0.min(self.size.columns.saturating_sub(1));
        (row, col)
    }

    fn clear(&mut self, _: &Clear, _: &mut Window, _: &mut Context<Self>) {
        // Form feed makes the shell redraw its prompt on a cleared screen.
        self.input(b"\x0c".as_slice());
    }

    fn send_tab(&mut self, _: &SendTab, _: &mut Window, _: &mut Context<Self>) {
        self.input(b"\t".as_slice());
    }

    fn send_shift_tab(&mut self, _: &SendShiftTab, _: &mut Window, _: &mut Context<Self>) {
        self.input(b"\x1b[Z".as_slice());
    }

    fn visible_cells(
        &self,
        font: &Font,
        theme_colors: TermThemeColors,
        link_active: bool,
        cx: &App,
    ) -> (Vec<VisibleBgSpan>, Vec<VisibleSegment>, Option<(usize, usize, CursorShape)>) {
        let term = self.term.lock();
        let content = term.renderable_content();
        let colors = content.colors;
        let offset = content.display_offset as i32;
        let selection = content.selection;
        let selection_bg = cx.theme().selection;
        let link_accent = cx.theme().primary;
        let hovered_link = self.hovered_link.as_ref();

        let font_bold = Font {
            weight: FontWeight::BOLD,
            ..font.clone()
        };
        let font_italic = Font {
            style: FontStyle::Italic,
            ..font.clone()
        };
        let font_bold_italic = Font {
            weight: FontWeight::BOLD,
            style: FontStyle::Italic,
            ..font.clone()
        };

        let mut bg_spans: Vec<VisibleBgSpan> = Vec::new();
        let mut segments: Vec<VisibleSegment> = Vec::with_capacity(self.size.lines.saturating_mul(2));

        // Open narrow-cell batch builder: collapses contiguous single-width cells
        // on the same row (bridging up to 4 spaces) into one `shape_line` call.
        let mut open_row: usize = usize::MAX;
        let mut open_start_col: usize = 0;
        let mut open_next_col: usize = 0;
        let mut pending_spaces: usize = 0;
        let mut open_text = String::new();
        let mut open_runs: SmallVec<[TextRun; 4]> = SmallVec::new();

        let flush_open = |segments: &mut Vec<VisibleSegment>,
                          open_row: &mut usize,
                          open_start_col: usize,
                          open_text: &mut String,
                          open_runs: &mut SmallVec<[TextRun; 4]>,
                          pending_spaces: &mut usize| {
            *pending_spaces = 0;
            if !open_text.is_empty() {
                segments.push(VisibleSegment {
                    row: *open_row,
                    start_col: open_start_col,
                    single_cell_width: None,
                    text: std::mem::take(open_text).into(),
                    runs: std::mem::take(open_runs),
                });
            }
            *open_row = usize::MAX;
        };

        let push_run = |runs: &mut SmallVec<[TextRun; 4]>,
                        len: usize,
                        run_font: &Font,
                        color: Hsla,
                        underline: Option<UnderlineStyle>,
                        strikethrough: Option<StrikethroughStyle>| {
            if let Some(last) = runs.last_mut()
                && last.color == color
                && last.font.weight == run_font.weight
                && last.font.style == run_font.style
                && last.underline == underline
                && last.strikethrough == strikethrough
            {
                last.len += len;
            } else {
                runs.push(TextRun {
                    len,
                    font: run_font.clone(),
                    color,
                    background_color: None,
                    underline,
                    strikethrough,
                });
            }
        };

        for indexed in content.display_iter {
            let row = indexed.point.line.0 + offset;
            if row < 0 || row as usize >= self.size.lines {
                continue;
            }
            let cell = indexed.cell;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }

            let mut fg = resolve_color(cell.fg, colors, true, theme_colors);
            let mut bg = match cell.bg {
                AnsiColor::Named(NamedColor::Background) => None,
                color => Some(resolve_color(color, colors, false, theme_colors)),
            };
            if cell.flags.contains(Flags::INVERSE) {
                let old_bg = bg.unwrap_or(theme_colors.bg);
                bg = Some(fg);
                fg = old_bg;
            }
            if cell.flags.contains(Flags::DIM) {
                fg = fg.opacity(if theme_colors.dark { 0.66 } else { 0.62 });
            }
            if selection.is_some_and(|s| s.contains(indexed.point)) {
                bg = Some(selection_bg);
            }

            let row_u = row as usize;
            let col_u = indexed.point.column.0;
            let is_wide = cell.flags.contains(Flags::WIDE_CHAR);
            let width_in_cells = if is_wide { 2. } else { 1. };

            if let Some(background) = bg {
                if let Some(last) = bg_spans.last_mut()
                    && last.row == row_u
                    && last.color == background
                    && (last.start_col as f32 + last.width_in_cells - col_u as f32).abs() < 0.01
                {
                    last.width_in_cells += width_in_cells;
                } else {
                    bg_spans.push(VisibleBgSpan {
                        row: row_u,
                        start_col: col_u,
                        width_in_cells,
                        color: background,
                    });
                }
            }

            let hovered_link_cell = hovered_link.is_some_and(|link| link.contains_cell(row_u, col_u));
            let underline = if hovered_link_cell {
                Some(UnderlineStyle {
                    thickness: px(if link_active { 1.5 } else { 1.0 }),
                    color: Some(if link_active { link_accent } else { fg.opacity(0.85) }),
                    wavy: false,
                })
            } else {
                cell.flags
                    .intersects(Flags::ALL_UNDERLINES)
                    .then(|| UnderlineStyle {
                        thickness: px(1.),
                        color: Some(fg),
                        wavy: cell.flags.contains(Flags::UNDERCURL),
                    })
            };
            let strikethrough = cell.flags.contains(Flags::STRIKEOUT).then(|| StrikethroughStyle {
                thickness: px(1.),
                color: Some(fg),
            });
            let ch = if cell.flags.contains(Flags::HIDDEN) || cell.c == '\0' {
                ' '
            } else {
                cell.c
            };
            let zerowidth = cell.zerowidth();

            // Blank space without decorations: bridge short space runs (<= 4) inside
            // an open segment so words on the same line stay in one `shape_line` call.
            if ch == ' ' && underline.is_none() && strikethrough.is_none() && zerowidth.is_none() {
                if open_row == row_u && col_u == open_next_col + pending_spaces && pending_spaces < 4 {
                    pending_spaces += 1;
                } else if open_row != usize::MAX {
                    flush_open(
                        &mut segments,
                        &mut open_row,
                        open_start_col,
                        &mut open_text,
                        &mut open_runs,
                        &mut pending_spaces,
                    );
                }
                continue;
            }

            let bold = cell.flags.contains(Flags::BOLD);
            let italic = cell.flags.contains(Flags::ITALIC);
            let run_font = match (bold, italic) {
                (false, false) => font,
                (true, false) => &font_bold,
                (false, true) => &font_italic,
                (true, true) => &font_bold_italic,
            };

            // Wide characters (CJK/emoji), combining marks, or non-ASCII symbols outside
            // fixed-cell box/block/braille blocks paint centered in their exact cell box;
            // printable ASCII and box-drawing/braille runs batch into row segments.
            let batchable = !is_wide
                && zerowidth.is_none()
                && (ch.is_ascii()
                    || matches!(ch, '\u{2500}'..='\u{259F}' | '\u{2800}'..='\u{28FF}'));
            if !batchable {
                if open_row != usize::MAX {
                    flush_open(
                        &mut segments,
                        &mut open_row,
                        open_start_col,
                        &mut open_text,
                        &mut open_runs,
                        &mut pending_spaces,
                    );
                }
                let mut text = String::new();
                text.push(ch);
                if let Some(zw) = zerowidth {
                    text.extend(zw);
                }
                let mut runs = SmallVec::new();
                runs.push(TextRun {
                    len: text.len(),
                    font: run_font.clone(),
                    color: fg,
                    background_color: None,
                    underline,
                    strikethrough,
                });
                segments.push(VisibleSegment {
                    row: row_u,
                    start_col: col_u,
                    single_cell_width: Some(width_in_cells),
                    text: text.into(),
                    runs,
                });
                continue;
            }

            if open_row != row_u || col_u != open_next_col + pending_spaces {
                if open_row != usize::MAX {
                    flush_open(
                        &mut segments,
                        &mut open_row,
                        open_start_col,
                        &mut open_text,
                        &mut open_runs,
                        &mut pending_spaces,
                    );
                }
                open_row = row_u;
                open_start_col = col_u;
            } else if pending_spaces > 0 {
                for _ in 0..pending_spaces {
                    open_text.push(' ');
                }
                push_run(&mut open_runs, pending_spaces, font, theme_colors.fg, None, None);
                pending_spaces = 0;
            }

            let start_len = open_text.len();
            open_text.push(ch);
            push_run(
                &mut open_runs,
                open_text.len() - start_len,
                run_font,
                fg,
                underline,
                strikethrough,
            );
            open_next_col = col_u + 1;
        }

        if open_row != usize::MAX {
            flush_open(
                &mut segments,
                &mut open_row,
                open_start_col,
                &mut open_text,
                &mut open_runs,
                &mut pending_spaces,
            );
        }

        let cursor = (content.cursor.shape != CursorShape::Hidden && !self.exited)
            .then(|| {
                let row = content.cursor.point.line.0 + offset;
                (row >= 0 && (row as usize) < self.size.lines).then(|| {
                    (row as usize, content.cursor.point.column.0, content.cursor.shape)
                })
            })
            .flatten();

        (bg_spans, segments, cursor)
    }
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range_utf16: std::ops::Range<usize>,
        adjusted_range: &mut Option<std::ops::Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let start = utf16_to_utf8_offset(&self.marked_text, range_utf16.start);
        let end = utf16_to_utf8_offset(&self.marked_text, range_utf16.end).max(start);
        adjusted_range.replace(
            utf8_to_utf16_offset(&self.marked_text, start)
                ..utf8_to_utf16_offset(&self.marked_text, end),
        );
        Some(self.marked_text[start..end].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let range = if self.marked_text.is_empty() {
            0..0
        } else {
            let len = self.marked_text.encode_utf16().count();
            self.marked_selected_range
                .clone()
                .map(|r| r.start.min(len)..r.end.min(len))
                .unwrap_or(len..len)
        };
        Some(UTF16Selection { range, reversed: false })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<std::ops::Range<usize>> {
        (!self.marked_text.is_empty()).then(|| 0..self.marked_text.encode_utf16().count())
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.marked_text.is_empty() || self.marked_selected_range.is_some() {
            self.marked_text.clear();
            self.marked_selected_range = None;
            cx.notify();
        }
    }

    fn paste(&mut self, item: ClipboardItem, _window: &mut Window, cx: &mut Context<Self>) {
        self.paste_clipboard_item(&item, cx);
    }

    fn replace_text_in_range(
        &mut self,
        _range_utf16: Option<std::ops::Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text.clear();
        self.marked_selected_range = None;
        if !text.is_empty() {
            self.input(text.as_bytes().to_vec());
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<std::ops::Range<usize>>,
        new_text: &str,
        new_selected_range: Option<std::ops::Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text = new_text.to_string();
        self.marked_selected_range = new_selected_range;
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: std::ops::Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let (row, col) = self.cursor_grid_position();
        Some(Bounds::new(
            element_bounds.origin
                + point(
                    self.size.cell_width * col as f32,
                    self.size.cell_height * row as f32,
                ),
            size(self.size.cell_width, self.size.cell_height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

fn utf16_to_utf8_offset(text: &str, offset_utf16: usize) -> usize {
    let mut utf16 = 0;
    for (idx, ch) in text.char_indices() {
        if utf16 >= offset_utf16 {
            return idx;
        }
        utf16 += ch.len_utf16();
    }
    text.len()
}

fn utf8_to_utf16_offset(text: &str, offset_utf8: usize) -> usize {
    text[..offset_utf8.min(text.len())].encode_utf16().count()
}

fn format_pasted_paths(paths: &[PathBuf]) -> String {
    let formatted: Vec<String> = paths
        .iter()
        .map(|path| {
            let raw = path.to_string_lossy();
            #[cfg(windows)]
            {
                if raw.contains(char::is_whitespace) {
                    format!("\"{raw}\"")
                } else {
                    raw.into_owned()
                }
            }
            #[cfg(not(windows))]
            {
                let mut out = String::with_capacity(raw.len());
                for ch in raw.chars() {
                    if matches!(
                        ch,
                        ' ' | '\t' | '\\' | '\'' | '"' | '(' | ')' | '[' | ']' | '&' | ';' | '$' | '`' | '|' | '<' | '>' | '*' | '?' | '!' | '#' | '~'
                    ) {
                        out.push('\\');
                    }
                    out.push(ch);
                }
                out
            }
        })
        .collect();
    format!("{} ", formatted.join(" "))
}

async fn upload_pasted_file(machine: &str, path: &std::path::Path) -> anyhow::Result<PathBuf> {
    use base64::Engine as _;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "paste.png".to_string());
    let read_path = path.to_path_buf();
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(&read_path))
        .await
        .context("upload reader task panicked")?
        .with_context(|| path.display().to_string())?;
    let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let via_sync = crate::agl_bridge::backend_for(Some(machine), crate::sync::SERVICE)
        .call("files.put", serde_json::json!({ "name": name, "data": data }))
        .await;
    if let Ok(reply) = via_sync {
        if let Some(remote) = reply["path"].as_str().filter(|p| !p.is_empty()) {
            return Ok(PathBuf::from(remote));
        }
    }
    if crate::ssh::is_ssh(machine) {
        return crate::ssh::upload(machine, path).await;
    }
    anyhow::bail!("failed to upload pasted file to {machine}")
}

async fn deliver_pasted_paths(
    this: WeakEntity<TerminalView>,
    machine: Option<String>,
    local_paths: Vec<PathBuf>,
    cx: &mut AsyncApp,
) {
    let final_paths = match machine {
        None => local_paths,
        Some(machine) => {
            let uploaded: Vec<PathBuf> = crate::agl_bridge::spawn(async move {
                let mut out = Vec::with_capacity(local_paths.len());
                for path in &local_paths {
                    if let Ok(remote) = upload_pasted_file(&machine, path).await {
                        out.push(remote);
                    }
                }
                Ok(out)
            })
            .await
            .unwrap_or_default();
            if uploaded.is_empty() {
                return;
            }
            uploaded
        }
    };
    let formatted = format_pasted_paths(&final_paths);
    let _ = this.update(cx, |this, cx| {
        this.paste_text(&formatted);
        cx.notify();
    });
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        // A remote shell ends when its channel does.
        if let Link::Local(notifier) = &self.link {
            let _ = notifier.0.send(Msg::Shutdown);
        }
    }
}

/// Carry a shell on the device `connect` reaches to `term`: its output in,
/// keys and sizes out, until either side ends.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
async fn run_remote(
    connect: impl Future<Output = anyhow::Result<crate::remote::Ws>>,
    device: String,
    resolve_cwd: impl Future<Output = anyhow::Result<Option<PathBuf>>>,
    bot: Option<String>,
    command: Option<(String, bool)>,
    size: TermSize,
    term: Arc<FairMutex<Term<Listener>>>,
    listener: Listener,
    remote_exit: Option<mpsc::UnboundedSender<Option<bool>>>,
    mut from_view: tokio::sync::mpsc::UnboundedReceiver<RemoteMsg>,
) {
    use crate::i18n::{t, tf};
    use serde_json::{Value, json};

    let mut parser: Processor = Processor::new();
    let mut print = |term: &FairMutex<Term<Listener>>, bytes: &[u8]| {
        // A program that never ends a synchronized update still gets drawn.
        if parser.sync_timeout().sync_timeout().is_some_and(|at| at <= std::time::Instant::now()) {
            parser.stop_sync(&mut *term.lock());
        }
        parser.advance(&mut *term.lock(), bytes);
        listener.send_event(TermEvent::Wakeup);
    };
    let refused = |err: String| {
        let mut text = tf("Could not open a terminal on {device}: {err}", &[("device", device.clone()), ("err", err.clone())]);
        // An older CodeAny there has no terminal to offer.
        if err.contains("unknown service") {
            text.push_str("\r\n");
            text.push_str(t("Update CodeAny on that device to use its terminal here."));
        }
        text.replace('\n', "\r\n").replace("\r\r\n", "\r\n")
    };
    let emit_exit = |success: Option<bool>| {
        if let Some(tx) = &remote_exit {
            let _ = tx.unbounded_send(success);
        } else {
            listener.send_event(TermEvent::Exit);
        }
    };

    let mut cols = size.columns as u16;
    let mut rows = size.lines as u16;
    let mut pending_input: Vec<Vec<u8>> = Vec::new();
    let mut measured = match wait_initial_resize(&mut from_view, &mut cols, &mut rows, &mut pending_input, 250).await {
        InitialResize::Closed => return,
        InitialResize::Ready { measured } => measured,
    };

    let one_shot_cmd = command.as_ref().filter(|(_, keep_open)| !*keep_open).map(|(c, _)| c.clone());
    let (mut sink, mut stream) = match tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let cwd = resolve_cwd.await?;
        let ws = connect.await?;
        anyhow::Ok((cwd, ws))
    })
    .await
    {
        Ok(Ok((cwd, ws))) => {
            if !drain_pending_view_msgs(&mut from_view, &mut cols, &mut rows, &mut pending_input, &mut measured) {
                return;
            }
            let (mut sink, stream) = ws.split();
            let mut open_obj = json!({ "cwd": cwd, "bot": bot, "cols": cols, "rows": rows });
            if let Some(cmd) = &one_shot_cmd {
                open_obj["command"] = json!(cmd);
            }
            let open = json!({ "open": open_obj });
            if let Err(err) = sink.send(Message::Text(open.to_string().into())).await {
                print(&term, refused(format!("{err:#}")).as_bytes());
                emit_exit(Some(false));
                return;
            }
            (sink, stream)
        }
        other => {
            let err = match other {
                Ok(Err(err)) => format!("{err:#}"),
                Err(_) => t("that device did not answer").to_string(),
                Ok(Ok(_)) => unreachable!(),
            };
            print(&term, refused(err).as_bytes());
            emit_exit(Some(false));
            return;
        }
    };
    let server_ran_command = match tokio::time::timeout(std::time::Duration::from_secs(20), stream.next()).await {
        Ok(Some(Ok(Message::Text(reply)))) => {
            let reply: Value = serde_json::from_str(&reply).unwrap_or_default();
            if let Some(err) = reply["error"].as_str() {
                print(&term, refused(err.to_string()).as_bytes());
                emit_exit(Some(false));
                return;
            }
            reply["command"].as_bool().unwrap_or(false)
        }
        other => {
            let err = match other {
                Ok(Some(Err(err))) => format!("{err:#}"),
                Err(_) => t("that device did not answer").to_string(),
                _ => t("the connection closed").to_string(),
            };
            print(&term, refused(err).as_bytes());
            emit_exit(Some(false));
            return;
        }
    };

    let (prev_cols, prev_rows) = (cols, rows);
    if !drain_pending_view_msgs(&mut from_view, &mut cols, &mut rows, &mut pending_input, &mut measured) {
        let _ = sink.close().await;
        return;
    }
    if (cols, rows) != (prev_cols, prev_rows) {
        let _ = sink
            .send(Message::Text(json!({ "resize": { "cols": cols, "rows": rows } }).to_string().into()))
            .await;
    }
    for bytes in pending_input.drain(..) {
        let _ = sink.send(Message::Binary(bytes.into())).await;
    }

    if let Some((cmd, keep_open)) = command {
        if keep_open {
            let _ = sink.send(Message::Binary(format!("{cmd}\r").into_bytes().into())).await;
        } else if !server_ran_command {
            // Older remote `pty_host` ignored `open.command` and opened a login shell:
            // run the command in that shell and exit with its status.
            let _ = sink.send(Message::Binary(format!("{cmd}; exit $?\r").into_bytes().into())).await;
        }
    }

    let mut exit_success: Option<bool> = None;
    let keepalive = REMOTE_KEEPALIVE;
    let tick_period = keepalive.tick_period();
    let mut keepalive_tick = tokio::time::interval(tick_period);
    keepalive_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive_tick.tick().await;
    let mut last_seen = Instant::now();
    let mut last_seen_wall = std::time::SystemTime::now();
    let mut pending_probe_since: Option<Instant> = None;

    loop {
        tokio::select! {
            message = stream.next() => match message {
                Some(Ok(Message::Binary(bytes))) => {
                    last_seen = Instant::now();
                    last_seen_wall = std::time::SystemTime::now();
                    pending_probe_since = None;
                    print(&term, &bytes);
                }
                // `{"exit":true,"success":...}`: the shell or command ended.
                Some(Ok(Message::Text(text))) => {
                    let msg: Value = serde_json::from_str(&text).unwrap_or_default();
                    exit_success = msg["success"].as_bool();
                    break;
                }
                Some(Ok(Message::Ping(data))) => {
                    last_seen = Instant::now();
                    last_seen_wall = std::time::SystemTime::now();
                    pending_probe_since = None;
                    if !ws_send(&mut sink, Message::Pong(data), keepalive.write_timeout).await {
                        break;
                    }
                }
                Some(Ok(Message::Pong(_))) => {
                    last_seen = Instant::now();
                    last_seen_wall = std::time::SystemTime::now();
                    pending_probe_since = None;
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {
                    last_seen = Instant::now();
                    last_seen_wall = std::time::SystemTime::now();
                    pending_probe_since = None;
                }
            },
            _ = keepalive_tick.tick() => {
                if last_seen.elapsed() >= keepalive.idle_timeout
                    || pending_probe_since.is_some_and(|at| at.elapsed() >= keepalive.pong_timeout)
                {
                    break;
                }
                let wall_stale = last_seen_wall
                    .elapsed()
                    .is_ok_and(|d| d >= keepalive.ping_interval);
                if pending_probe_since.is_none()
                    && (last_seen.elapsed() >= keepalive.ping_interval || wall_stale)
                {
                    if !ws_send(&mut sink, Message::Ping(Vec::new().into()), keepalive.write_timeout).await {
                        break;
                    }
                    pending_probe_since = Some(Instant::now());
                }
            }
            message = from_view.recv() => {
                let (is_input, message) = match message {
                    Some(RemoteMsg::Input(bytes)) => (true, Message::Binary(bytes.into())),
                    Some(RemoteMsg::Resize { cols, rows }) => (
                        false,
                        Message::Text(json!({ "resize": { "cols": cols, "rows": rows } }).to_string().into()),
                    ),
                    // The view closed: so does the shell.
                    None => {
                        ws_close(&mut sink).await;
                        return;
                    }
                };
                if !ws_send(&mut sink, message, keepalive.write_timeout).await {
                    break;
                }
                if is_input && pending_probe_since.is_none() {
                    let silent = last_seen.elapsed() >= keepalive.input_probe_after
                        || last_seen_wall
                            .elapsed()
                            .is_ok_and(|d| d >= keepalive.input_probe_after);
                    if silent {
                        if !ws_send(&mut sink, Message::Ping(Vec::new().into()), keepalive.write_timeout).await {
                            break;
                        }
                        pending_probe_since = Some(Instant::now());
                    }
                }
            }
        }
    }
    emit_exit(exit_success);
}

#[derive(Clone, Copy)]
struct RemoteKeepalive {
    /// How often to probe an idle remote PTY WebSocket with a Ping frame.
    ping_interval: Duration,
    /// When the user types after this much silence from the server, immediately
    /// piggyback a Ping so half-open links are detected quickly instead of
    /// silently swallowing keystrokes.
    input_probe_after: Duration,
    /// How long to wait for any frame after sending a Ping before reconnecting.
    pong_timeout: Duration,
    /// Hard idle deadline with zero frames received from the peer.
    idle_timeout: Duration,
    /// Max time a single `sink.send(...)` may block before declaring the link stalled.
    write_timeout: Duration,
    /// Timeout for establishing a connection / completing the attach handshake.
    connect_timeout: Duration,
}

impl RemoteKeepalive {
    fn tick_period(self) -> Duration {
        let half_pong = self.pong_timeout / 2;
        self.ping_interval
            .min(half_pong)
            .max(Duration::from_millis(20))
    }
}

const REMOTE_KEEPALIVE: RemoteKeepalive = RemoteKeepalive {
    ping_interval: Duration::from_secs(20),
    input_probe_after: Duration::from_secs(5),
    pong_timeout: Duration::from_secs(12),
    idle_timeout: Duration::from_secs(60),
    write_timeout: Duration::from_secs(15),
    connect_timeout: Duration::from_secs(20),
};

async fn ws_send<S>(sink: &mut S, msg: Message, timeout: Duration) -> bool
where
    S: futures::Sink<Message> + Unpin,
{
    matches!(tokio::time::timeout(timeout, sink.send(msg)).await, Ok(Ok(())))
}

async fn ws_close<S>(sink: &mut S)
where
    S: futures::Sink<Message> + Unpin,
{
    let _ = tokio::time::timeout(Duration::from_secs(2), sink.close()).await;
}

/// Attach to a persistent multiplexer session on `codeany.pty`, replaying its
/// buffered scrollback, streaming live output + structured metadata, and
/// automatically reconnecting across network switches or sleep/wake cycles.
#[allow(clippy::too_many_arguments)]
async fn run_mux(
    machine: Option<String>,
    device: String,
    session_id: String,
    cwd: Option<PathBuf>,
    restart: bool,
    size: TermSize,
    term: Arc<FairMutex<Term<Listener>>>,
    listener: Listener,
    meta_tx: mpsc::UnboundedSender<crate::pty_host::MuxMeta>,
    reconnecting_tx: mpsc::UnboundedSender<bool>,
    from_view: tokio::sync::mpsc::UnboundedReceiver<RemoteMsg>,
) {
    let connect_machine = machine.clone();
    run_mux_with_connector(
        machine,
        device,
        session_id,
        cwd,
        restart,
        size,
        term,
        listener,
        meta_tx,
        reconnecting_tx,
        from_view,
        REMOTE_KEEPALIVE,
        move || {
            let m = connect_machine.clone();
            async move { crate::agl_bridge::open(m.as_deref(), crate::pty_host::SERVICE).await }
        },
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_mux_with_connector<F, Fut>(
    machine: Option<String>,
    device: String,
    session_id: String,
    cwd: Option<PathBuf>,
    mut restart: bool,
    size: TermSize,
    term: Arc<FairMutex<Term<Listener>>>,
    listener: Listener,
    meta_tx: mpsc::UnboundedSender<crate::pty_host::MuxMeta>,
    reconnecting_tx: mpsc::UnboundedSender<bool>,
    mut from_view: tokio::sync::mpsc::UnboundedReceiver<RemoteMsg>,
    keepalive: RemoteKeepalive,
    mut connect_ws: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<crate::remote::Ws>>,
{
    use crate::i18n::{t, tf};
    use serde_json::{Value, json};
    use std::time::Duration;

    let mut parser: Processor = Processor::new();
    let print = |parser: &mut Processor, term: &FairMutex<Term<Listener>>, bytes: &[u8]| {
        if parser.sync_timeout().sync_timeout().is_some_and(|at| at <= std::time::Instant::now()) {
            parser.stop_sync(&mut *term.lock());
        }
        parser.advance(&mut *term.lock(), bytes);
        listener.send_event(TermEvent::Wakeup);
    };
    let refused = |err: String| {
        let mut text = tf(
            "Could not open a terminal on {device}: {err}",
            &[("device", device.clone()), ("err", err.clone())],
        );
        if err.contains("unknown service") {
            text.push_str("\r\n");
            text.push_str(t("Update CodeAny on that device to use its terminal here."));
        }
        text.replace('\n', "\r\n").replace("\r\r\n", "\r\n")
    };

    let is_remote = machine.is_some();
    let mut reconnecting_state = false;
    let mut set_reconnecting = |next: bool| {
        if reconnecting_state != next {
            reconnecting_state = next;
            let _ = reconnecting_tx.unbounded_send(next);
        }
    };

    let mut cols = size.columns as u16;
    let mut rows = size.lines as u16;
    let mut pending_input: Vec<Vec<u8>> = Vec::new();
    let mut attached_once = false;
    let mut legacy_open = false;
    let mut backoff_ms: u64 = 400;

    // Wait for the view's first settled layout bounds so the PTY starts
    // (or reattaches) at the real pane width instead of hardcoded 80x24.
    let mut measured = match wait_initial_resize(&mut from_view, &mut cols, &mut rows, &mut pending_input, 500).await {
        InitialResize::Closed => return,
        InitialResize::Ready { measured } => measured,
    };

    loop {
        if !drain_pending_view_msgs(&mut from_view, &mut cols, &mut rows, &mut pending_input, &mut measured) {
            return;
        }

        // Connect first (which may spawn `pty-daemon` on the very first pane)
        // and drain any layout resizes that arrived while connecting before
        // sending `attach` with the freshest dimensions.
        let ws = match tokio::time::timeout(keepalive.connect_timeout, connect_ws()).await {
            Ok(Ok(ws)) => ws,
            other => {
                if !attached_once {
                    if let (Some(ssh_machine), Ok(Err(err))) = (machine.as_deref(), &other) {
                        if crate::ssh::is_ssh(ssh_machine)
                            && crate::ssh::is_pty_unsupported(err)
                            && run_ssh_fallback(
                                ssh_machine,
                                cwd.as_deref(),
                                size,
                                cols,
                                rows,
                                term.clone(),
                                listener.clone(),
                                &mut from_view,
                            )
                            .await
                        {
                            return;
                        }
                    }
                    let err = match other {
                        Ok(Err(err)) => format!("{err:#}"),
                        Err(_) => t("that device did not answer").to_string(),
                        Ok(Ok(_)) => unreachable!(),
                    };
                    print(&mut parser, &term, refused(err).as_bytes());
                    listener.send_event(TermEvent::Exit);
                    return;
                }
                set_reconnecting(true);
                let Some(woke_on_input) =
                    wait_for_reconnect(&mut from_view, &mut cols, &mut rows, &mut measured, backoff_ms).await
                else {
                    return;
                };
                backoff_ms = if woke_on_input { 400 } else { (backoff_ms * 2).min(5_000) };
                continue;
            }
        };

        if !drain_pending_view_msgs(&mut from_view, &mut cols, &mut rows, &mut pending_input, &mut measured) {
            let (mut sink, _) = ws.split();
            ws_close(&mut sink).await;
            return;
        }
        let attach_cols = cols;
        let attach_rows = rows;
        let sent_attach_size = measured;

        let (mut sink, mut stream) = ws.split();
        let req = if legacy_open {
            json!({ "open": { "cwd": cwd, "cols": attach_cols, "rows": attach_rows } })
        } else {
            let mut attach = json!({
                "id": session_id,
                "cwd": cwd,
                "restart": restart,
            });
            if sent_attach_size {
                attach["cols"] = json!(attach_cols);
                attach["rows"] = json!(attach_rows);
            }
            json!({ "attach": attach })
        };

        let handshake = async {
            sink.send(Message::Text(req.to_string().into())).await?;
            anyhow::Ok(stream.next().await)
        };
        let replay_plan = match tokio::time::timeout(keepalive.connect_timeout, handshake).await {
            Ok(Ok(Some(Ok(Message::Text(reply))))) => {
                let reply: Value = serde_json::from_str(&reply).unwrap_or_default();
                if let Some(err) = reply["error"].as_str() {
                    // Older remote `codeany serve` only knows `open`, not `attach`:
                    // fall back transparently once.
                    if !legacy_open && err.contains("unknown request") {
                        legacy_open = true;
                        continue;
                    }
                    if !attached_once {
                        print(&mut parser, &term, refused(err.to_string()).as_bytes());
                        listener.send_event(TermEvent::Exit);
                        return;
                    }
                    // Transient error during reconnect: retry with backoff.
                    set_reconnecting(true);
                    let Some(woke_on_input) =
                        wait_for_reconnect(&mut from_view, &mut cols, &mut rows, &mut measured, backoff_ms).await
                    else {
                        return;
                    };
                    backoff_ms = if woke_on_input { 400 } else { (backoff_ms * 2).min(5_000) };
                    continue;
                }
                if attached_once && !legacy_open {
                    // Reset parser and screen cleanly before the daemon replays its scrollback.
                    parser = Processor::new();
                    print(&mut parser, &term, b"\x1bc");
                }
                if let Ok(meta) = serde_json::from_value::<crate::pty_host::MuxMeta>(reply["meta"].clone()) {
                    let _ = meta_tx.unbounded_send(meta);
                }
                attached_once = true;
                restart = false;
                backoff_ms = 400;
                set_reconnecting(false);
                parse_replay_plan(&reply)
            }
            other => {
                if !attached_once {
                    let err = match other {
                        Ok(Err(err)) => format!("{err:#}"),
                        Ok(Ok(Some(Err(err)))) => format!("{err:#}"),
                        Err(_) => t("that device did not answer").to_string(),
                        _ => t("the connection closed").to_string(),
                    };
                    print(&mut parser, &term, refused(err).as_bytes());
                    listener.send_event(TermEvent::Exit);
                    return;
                }
                set_reconnecting(true);
                let Some(woke_on_input) =
                    wait_for_reconnect(&mut from_view, &mut cols, &mut rows, &mut measured, backoff_ms).await
                else {
                    return;
                };
                backoff_ms = if woke_on_input { 400 } else { (backoff_ms * 2).min(5_000) };
                continue;
            }
        };

        let mut shell_exited = false;
        let mut replay_disconnected = false;
        if let Some(plan) = replay_plan {
            let mut replay_buf: Vec<u8> = Vec::with_capacity(plan.total_bytes);
            let read_replay = tokio::time::timeout(Duration::from_secs(10), async {
                while replay_buf.len() < plan.total_bytes {
                    match stream.next().await {
                        Some(Ok(Message::Binary(bytes))) => {
                            replay_buf.extend_from_slice(&bytes);
                        }
                        Some(Ok(Message::Text(text))) => {
                            let msg: Value = serde_json::from_str(&text).unwrap_or_default();
                            if msg["exit"].as_bool() == Some(true) {
                                shell_exited = true;
                                break;
                            }
                            if msg["meta"].is_object() {
                                if let Ok(meta) = serde_json::from_value::<crate::pty_host::MuxMeta>(msg["meta"].clone()) {
                                    let _ = meta_tx.unbounded_send(meta);
                                }
                            }
                        }
                        Some(Ok(Message::Ping(data))) => {
                            if !ws_send(&mut sink, Message::Pong(data), keepalive.write_timeout).await {
                                replay_disconnected = true;
                                break;
                            }
                        }
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                            replay_disconnected = true;
                            break;
                        }
                        Some(Ok(_)) => {}
                    }
                }
            })
            .await;

            if read_replay.is_err() {
                replay_disconnected = true;
            }
            if !replay_buf.is_empty() {
                let split = plan.total_bytes.min(replay_buf.len());
                apply_replay(
                    &mut parser,
                    &term,
                    &replay_buf[..split],
                    plan.initial_size,
                    &plan.resizes,
                    size.cell_width,
                    size.cell_height,
                );
                listener.send_event(TermEvent::Wakeup);
                if split < replay_buf.len() {
                    print(&mut parser, &term, &replay_buf[split..]);
                }
            }
            if shell_exited {
                set_reconnecting(false);
                listener.send_event(TermEvent::Exit);
                return;
            }
            if replay_disconnected {
                set_reconnecting(true);
                let Some(woke_on_input) =
                    wait_for_reconnect(&mut from_view, &mut cols, &mut rows, &mut measured, backoff_ms).await
                else {
                    return;
                };
                backoff_ms = if woke_on_input { 400 } else { (backoff_ms * 2).min(5_000) };
                continue;
            }
        }

        if !drain_pending_view_msgs(&mut from_view, &mut cols, &mut rows, &mut pending_input, &mut measured) {
            ws_close(&mut sink).await;
            return;
        }
        if measured && (!sent_attach_size || (cols, rows) != (attach_cols, attach_rows)) {
            let msg = json!({ "resize": { "cols": cols, "rows": rows } }).to_string();
            if !ws_send(&mut sink, Message::Text(msg.into()), keepalive.write_timeout).await {
                set_reconnecting(true);
                let Some(woke_on_input) =
                    wait_for_reconnect(&mut from_view, &mut cols, &mut rows, &mut measured, backoff_ms).await
                else {
                    return;
                };
                backoff_ms = if woke_on_input { 400 } else { (backoff_ms * 2).min(5_000) };
                continue;
            }
        }
        let mut send_failed = false;
        for bytes in pending_input.drain(..) {
            if !ws_send(&mut sink, Message::Binary(bytes.into()), keepalive.write_timeout).await {
                send_failed = true;
                break;
            }
        }
        if send_failed {
            set_reconnecting(true);
            let Some(woke_on_input) =
                wait_for_reconnect(&mut from_view, &mut cols, &mut rows, &mut measured, backoff_ms).await
            else {
                return;
            };
            backoff_ms = if woke_on_input { 400 } else { (backoff_ms * 2).min(5_000) };
            continue;
        }

        let mut keepalive_tick = tokio::time::interval(keepalive.tick_period());
        keepalive_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keepalive_tick.tick().await;
        let mut last_seen = Instant::now();
        let mut last_seen_wall = std::time::SystemTime::now();
        let mut pending_probe_since: Option<Instant> = None;

        let mut batch_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
        loop {
            tokio::select! {
                message = stream.next() => match message {
                    Some(Ok(Message::Binary(bytes))) => {
                        last_seen = Instant::now();
                        last_seen_wall = std::time::SystemTime::now();
                        pending_probe_since = None;
                        batch_buf.clear();
                        batch_buf.extend_from_slice(&bytes);
                        let mut disconnected = false;
                        let mut pending_pong = None;
                        // Drain immediately-ready frames before locking `term` so heavy
                        // agent streaming / build output parses in one batched lock.
                        while batch_buf.len() < 64 * 1024 {
                            match stream.next().now_or_never() {
                                Some(Some(Ok(Message::Binary(more)))) => {
                                    batch_buf.extend_from_slice(&more);
                                }
                                Some(Some(Ok(Message::Text(text)))) => {
                                    let msg: Value = serde_json::from_str(&text).unwrap_or_default();
                                    if msg["exit"].as_bool() == Some(true) {
                                        shell_exited = true;
                                        disconnected = true;
                                        break;
                                    }
                                    if msg["meta"].is_object() {
                                        if let Ok(meta) = serde_json::from_value::<crate::pty_host::MuxMeta>(msg["meta"].clone()) {
                                            let _ = meta_tx.unbounded_send(meta);
                                        }
                                    }
                                }
                                Some(Some(Ok(Message::Ping(data)))) => {
                                    pending_pong = Some(data);
                                }
                                Some(Some(Ok(Message::Close(_)))) | Some(Some(Err(_))) | Some(None) => {
                                    disconnected = true;
                                    break;
                                }
                                Some(Some(Ok(_))) => {}
                                None => break,
                            }
                        }
                        print(&mut parser, &term, &batch_buf);
                        if disconnected {
                            break;
                        }
                        if let Some(data) = pending_pong {
                            if !ws_send(&mut sink, Message::Pong(data), keepalive.write_timeout).await {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        last_seen = Instant::now();
                        last_seen_wall = std::time::SystemTime::now();
                        pending_probe_since = None;
                        let msg: Value = serde_json::from_str(&text).unwrap_or_default();
                        if msg["exit"].as_bool() == Some(true) {
                            shell_exited = true;
                            break;
                        }
                        if msg["meta"].is_object() {
                            if let Ok(meta) = serde_json::from_value::<crate::pty_host::MuxMeta>(msg["meta"].clone()) {
                                let _ = meta_tx.unbounded_send(meta);
                            }
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        last_seen = Instant::now();
                        last_seen_wall = std::time::SystemTime::now();
                        pending_probe_since = None;
                        if !ws_send(&mut sink, Message::Pong(data), keepalive.write_timeout).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_seen = Instant::now();
                        last_seen_wall = std::time::SystemTime::now();
                        pending_probe_since = None;
                    }
                    // Transport drop: break inner loop to auto-reconnect!
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {
                        last_seen = Instant::now();
                        last_seen_wall = std::time::SystemTime::now();
                        pending_probe_since = None;
                    }
                },
                _ = keepalive_tick.tick(), if is_remote => {
                    if last_seen.elapsed() >= keepalive.idle_timeout
                        || pending_probe_since.is_some_and(|at| at.elapsed() >= keepalive.pong_timeout)
                    {
                        break;
                    }
                    // Also check wall-clock elapsed so waking from macOS sleep
                    // (where monotonic `Instant` pauses) triggers an immediate probe.
                    let wall_stale = last_seen_wall
                        .elapsed()
                        .is_ok_and(|d| d >= keepalive.ping_interval);
                    if pending_probe_since.is_none()
                        && (last_seen.elapsed() >= keepalive.ping_interval || wall_stale)
                    {
                        if !ws_send(&mut sink, Message::Ping(Vec::new().into()), keepalive.write_timeout).await {
                            break;
                        }
                        pending_probe_since = Some(Instant::now());
                    }
                }
                message = from_view.recv() => {
                    let mut sent_input = false;
                    match message {
                        Some(RemoteMsg::Input(bytes)) => {
                            if !ws_send(&mut sink, Message::Binary(bytes.into()), keepalive.write_timeout).await {
                                break;
                            }
                            sent_input = true;
                        }
                        Some(RemoteMsg::Resize { cols: mut c, rows: mut r }) => {
                            // Coalesce queued divider-drag resizes so we don't flood
                            // running TUI agents with redundant SIGWINCH storms.
                            let mut closed = false;
                            let mut queued_inputs: Vec<Vec<u8>> = Vec::new();
                            loop {
                                match from_view.try_recv() {
                                    Ok(RemoteMsg::Resize { cols: nc, rows: nr }) => {
                                        c = nc;
                                        r = nr;
                                    }
                                    Ok(RemoteMsg::Input(bytes)) => queued_inputs.push(bytes),
                                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                                        closed = true;
                                        break;
                                    }
                                }
                            }
                            if closed {
                                ws_close(&mut sink).await;
                                return;
                            }
                            cols = c;
                            rows = r;
                            measured = true;
                            if !ws_send(
                                &mut sink,
                                Message::Text(json!({ "resize": { "cols": c, "rows": r } }).to_string().into()),
                                keepalive.write_timeout,
                            )
                            .await
                            {
                                break;
                            }
                            let mut failed = false;
                            for input in queued_inputs {
                                if !ws_send(&mut sink, Message::Binary(input.into()), keepalive.write_timeout).await {
                                    failed = true;
                                    break;
                                }
                                sent_input = true;
                            }
                            if failed {
                                break;
                            }
                        }
                        // The view closed: detach cleanly while the daemon keeps the session alive.
                        None => {
                            ws_close(&mut sink).await;
                            return;
                        }
                    }
                    if is_remote && sent_input && pending_probe_since.is_none() {
                        let silent = last_seen.elapsed() >= keepalive.input_probe_after
                            || last_seen_wall
                                .elapsed()
                                .is_ok_and(|d| d >= keepalive.input_probe_after);
                        if silent {
                            if !ws_send(&mut sink, Message::Ping(Vec::new().into()), keepalive.write_timeout).await {
                                break;
                            }
                            pending_probe_since = Some(Instant::now());
                        }
                    }
                }
            }
        }

        if shell_exited || legacy_open {
            set_reconnecting(false);
            listener.send_event(TermEvent::Exit);
            return;
        }
        // Connection dropped (or went half-open) while shell is still alive on daemon/VPS: auto-reconnect!
        ws_close(&mut sink).await;
        set_reconnecting(true);
        let Some(woke_on_input) =
            wait_for_reconnect(&mut from_view, &mut cols, &mut rows, &mut measured, backoff_ms).await
        else {
            return;
        };
        backoff_ms = if woke_on_input { 400 } else { (backoff_ms * 2).min(5_000) };
    }
}

/// Fall back to a direct `ssh -t` shell inside a local PTY when an SSH server
/// is still running an older `codeany serve` that does not yet expose `/pty`.
#[allow(clippy::too_many_arguments)]
async fn run_ssh_fallback(
    machine: &str,
    cwd: Option<&std::path::Path>,
    size: TermSize,
    mut cols: u16,
    mut rows: u16,
    term: Arc<FairMutex<Term<Listener>>>,
    listener: Listener,
    from_view: &mut tokio::sync::mpsc::UnboundedReceiver<RemoteMsg>,
) -> bool {
    let Some((program, args, extra_env)) = crate::ssh::shell(machine, cwd, None, None) else {
        return false;
    };
    let mut pending_input = Vec::new();
    loop {
        match from_view.try_recv() {
            Ok(RemoteMsg::Resize { cols: c, rows: r }) => {
                cols = c;
                rows = r;
            }
            Ok(RemoteMsg::Input(bytes)) => pending_input.push(bytes),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return true,
        }
    }

    let mut env = std::collections::HashMap::new();
    env.insert("TERM".to_string(), "xterm-256color".to_string());
    env.insert("COLORTERM".to_string(), "truecolor".to_string());
    env.insert("TERM_PROGRAM".to_string(), "codeany".to_string());
    env.insert("PATH".to_string(), crate::surfaces::shell_path().to_string_lossy().into_owned());
    env.extend(extra_env);

    let options = tty::Options {
        shell: Some(tty::Shell::new(program, args)),
        working_directory: None,
        drain_on_exit: true,
        env,
        #[cfg(windows)]
        escape_args: true,
    };
    let window_size = WindowSize {
        num_lines: rows,
        num_cols: cols,
        cell_width: f32::from(size.cell_width) as u16,
        cell_height: f32::from(size.cell_height) as u16,
    };
    let Ok(pty) = tty::new(&options, window_size, 0) else {
        return false;
    };
    let Ok(event_loop) = EventLoop::new(term, listener, pty, true, false) else {
        return false;
    };
    let mut notifier = Notifier(event_loop.channel());
    event_loop.spawn();

    for bytes in pending_input {
        notifier.notify(bytes);
    }
    while let Some(msg) = from_view.recv().await {
        match msg {
            RemoteMsg::Input(bytes) => notifier.notify(bytes),
            RemoteMsg::Resize { cols: c, rows: r } => {
                cols = c;
                rows = r;
                notifier.on_resize(WindowSize {
                    num_lines: rows,
                    num_cols: cols,
                    cell_width: f32::from(size.cell_width) as u16,
                    cell_height: f32::from(size.cell_height) as u16,
                });
            }
        }
    }
    let _ = notifier.0.send(Msg::Shutdown);
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReplayPlan {
    total_bytes: usize,
    initial_size: (u16, u16),
    resizes: Vec<(usize, u16, u16)>,
}

fn parse_replay_plan(reply: &serde_json::Value) -> Option<ReplayPlan> {
    let total_bytes = reply.get("replay_bytes")?.as_u64()? as usize;
    if total_bytes == 0 {
        return None;
    }
    let replay_cols = reply.get("replay_cols")?.as_u64()?.clamp(2, 1000) as u16;
    let replay_rows = reply.get("replay_rows")?.as_u64()?.clamp(1, 1000) as u16;
    let mut resizes: Vec<(usize, u16, u16)> = reply
        .get("replay_resizes")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|entry| {
                    let tuple = entry.as_array()?;
                    if tuple.len() < 3 {
                        return None;
                    }
                    let offset = tuple[0].as_u64()? as usize;
                    let cols = tuple[1].as_u64()?.clamp(2, 1000) as u16;
                    let rows = tuple[2].as_u64()?.clamp(1, 1000) as u16;
                    Some((offset.min(total_bytes), cols, rows))
                })
                .collect()
        })
        .unwrap_or_default();
    resizes.sort_by_key(|&(offset, _, _)| offset);
    Some(ReplayPlan {
        total_bytes,
        initial_size: (replay_cols, replay_rows),
        resizes,
    })
}

/// Replay a historical PTY scrollback snapshot at the exact `(cols, rows)`
/// dimensions that were active when each segment was emitted, then restore the
/// terminal grid to the view's live dimensions — all under a single `term` lock
/// so `render` never sees an intermediate size and zsh `PROMPT_SP` / Ink inline
/// TUIs never corrupt or leave ghost lines across width changes.
fn apply_replay<T: EventListener>(
    parser: &mut Processor,
    term: &FairMutex<Term<T>>,
    replay_bytes: &[u8],
    initial_size: (u16, u16),
    resizes: &[(usize, u16, u16)],
    cell_width: Pixels,
    cell_height: Pixels,
) {
    let mut t = term.lock();
    let live_cols = (t.columns() as u16).max(2);
    let live_rows = (t.screen_lines() as u16).max(1);
    let mut cur = (live_cols, live_rows);

    let resize_to = |t: &mut Term<T>, cur: &mut (u16, u16), target: (u16, u16)| {
        let target = (target.0.max(2), target.1.max(1));
        if *cur != target {
            t.resize(TermSize {
                columns: target.0 as usize,
                lines: target.1 as usize,
                cell_width,
                cell_height,
            });
            *cur = target;
        }
    };

    resize_to(&mut t, &mut cur, initial_size);
    let mut pos = 0usize;
    for &(offset, cols, rows) in resizes {
        let end = offset.min(replay_bytes.len());
        if end > pos {
            parser.advance(&mut *t, &replay_bytes[pos..end]);
            pos = end;
        }
        resize_to(&mut t, &mut cur, (cols, rows));
    }
    if pos < replay_bytes.len() {
        parser.advance(&mut *t, &replay_bytes[pos..]);
    }
    resize_to(&mut t, &mut cur, (live_cols, live_rows));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitialResize {
    Closed,
    Ready { measured: bool },
}

/// Drain any already-queued view messages, keeping the latest resize dimensions
/// and buffering any early user input. Returns `false` if the view closed.
fn drain_pending_view_msgs(
    from_view: &mut tokio::sync::mpsc::UnboundedReceiver<RemoteMsg>,
    cols: &mut u16,
    rows: &mut u16,
    pending_input: &mut Vec<Vec<u8>>,
    measured: &mut bool,
) -> bool {
    loop {
        match from_view.try_recv() {
            Ok(RemoteMsg::Resize { cols: c, rows: r }) => {
                *cols = c;
                *rows = r;
                *measured = true;
            }
            Ok(RemoteMsg::Input(bytes)) => pending_input.push(bytes),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => return true,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return false,
        }
    }
}

/// Wait briefly (up to `max_wait_ms`) for the first layout-measured resize from
/// `TerminalView::set_bounds`, then allow a short settle window (25ms) so
/// multi-frame layout shifts coalesce before the initial PTY open/attach.
async fn wait_initial_resize(
    from_view: &mut tokio::sync::mpsc::UnboundedReceiver<RemoteMsg>,
    cols: &mut u16,
    rows: &mut u16,
    pending_input: &mut Vec<Vec<u8>>,
    max_wait_ms: u64,
) -> InitialResize {
    const SETTLE_MS: u64 = 25;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(max_wait_ms);
    let max_sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(max_sleep);

    let mut measured = false;
    let settle = tokio::time::sleep(std::time::Duration::from_secs(3600));
    tokio::pin!(settle);

    loop {
        tokio::select! {
            _ = &mut max_sleep => {
                if !drain_pending_view_msgs(from_view, cols, rows, pending_input, &mut measured) {
                    return InitialResize::Closed;
                }
                return InitialResize::Ready { measured };
            }
            _ = &mut settle, if measured => {
                if !drain_pending_view_msgs(from_view, cols, rows, pending_input, &mut measured) {
                    return InitialResize::Closed;
                }
                return InitialResize::Ready { measured };
            }
            msg = from_view.recv() => match msg {
                Some(RemoteMsg::Resize { cols: c, rows: r }) => {
                    *cols = c;
                    *rows = r;
                    measured = true;
                    let next = (tokio::time::Instant::now() + std::time::Duration::from_millis(SETTLE_MS))
                        .min(deadline);
                    settle.as_mut().reset(next);
                }
                Some(RemoteMsg::Input(bytes)) => pending_input.push(bytes),
                None => return InitialResize::Closed,
            }
        }
    }
}

/// Sleep up to `delay_ms` before re-attaching while still tracking resize events
/// and exiting immediately if the view is closed. If the user types while waiting
/// on a backoff timer, wake up early (after a small floor) so reconnect retries
/// promptly. Returns `None` if the view closed, or `Some(woke_on_input)`.
async fn wait_for_reconnect(
    from_view: &mut tokio::sync::mpsc::UnboundedReceiver<RemoteMsg>,
    cols: &mut u16,
    rows: &mut u16,
    measured: &mut bool,
    delay_ms: u64,
) -> Option<bool> {
    let started = Instant::now();
    let min_retry_gap = Duration::from_millis(delay_ms.min(400));
    let sleep = tokio::time::sleep(std::time::Duration::from_millis(delay_ms));
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return Some(false),
            msg = from_view.recv() => match msg {
                Some(RemoteMsg::Resize { cols: c, rows: r }) => {
                    *cols = c;
                    *rows = r;
                    *measured = true;
                }
                Some(RemoteMsg::Input(_)) => {
                    if started.elapsed() >= min_retry_gap {
                        return Some(true);
                    }
                }
                None => return None,
            }
        }
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let theme_colors = TermThemeColors::from_theme(&theme);
        self.theme_colors = theme_colors;
        // A terminal lays text out in a grid, so it needs a monospace font.
        let font = font(theme.mono_font_family.clone());
        let font_size = terminal_font_size(theme.mono_font_size);
        let cell_height = line_height(font_size);
        let font_id = window.text_system().resolve_font(&font);
        let cell_width = ['M', 'W', 'm', '@'].into_iter()
            .filter_map(|ch| window.text_system().advance(font_id, font_size, ch).ok())
            .fold(font_size * 0.55, |width, advance| width.max(advance.width));

        self.link_modifier_down = link_modifier_active(&window.modifiers());
        let link_active = self.link_modifier_down;
        let (bg_spans, segments, cursor) = self.visible_cells(&font, theme_colors, link_active, cx);
        let mouse_reporting = self.term.lock().mode().intersects(TermMode::MOUSE_MODE);
        let link_cursor = self.hovered_link.is_some() && link_active;
        let hovered_hint = self.hovered_link.as_ref().and_then(|link| {
            let &(first_row, first_col, _) = link.spans.first()?;
            let &(last_row, _, _) = link.spans.last()?;
            Some((first_row, last_row, first_col, link.url.clone()))
        });
        let device_label = self
            .machine
            .as_deref()
            .map(crate::surfaces::preview::device_display_name);
        let focused = self.focus_handle.is_focused(window);
        let view = cx.entity();
        let view_for_input = view.clone();
        let focus_handle_for_input = self.focus_handle.clone();
        let marked_text = self.marked_text.clone();
        let fallback_cursor = (focused && !marked_text.is_empty())
            .then(|| cursor.map(|(r, c, _)| (r, c)).unwrap_or_else(|| self.cursor_grid_position()));

        div()
            .id("terminal")
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.background)
            .pl(px(PADDING_X))
            .pr(px(PADDING_X))
            .pt(px(PADDING_TOP))
            .pb(px(PADDING_BOTTOM))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::clear))
            .on_action(cx.listener(Self::send_tab))
            .on_action(cx.listener(Self::send_shift_tab))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
            .on_hover(cx.listener(Self::on_hover))
            .on_drop(cx.listener(Self::on_drop_paths))
            .on_scroll(cx.listener(Self::on_scroll))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .cursor(if link_cursor {
                CursorStyle::PointingHand
            } else if mouse_reporting {
                CursorStyle::Arrow
            } else {
                CursorStyle::IBeam
            })
            .child(
                div()
                    .relative()
                    .size_full()
                    .overflow_hidden()
                    .font_family(font.family.clone())
                    .text_size(font_size)
                    .line_height(cell_height)
                    .text_color(theme.foreground)
                    .child(
                        canvas(
                            move |bounds, _, cx| {
                                view.update(cx, |this, cx| this.set_bounds(bounds, cell_width, cell_height, cx))
                            },
                            move |bounds, _, window, cx| {
                                window.handle_input(
                                    &focus_handle_for_input,
                                    ElementInputHandler::new(bounds, view_for_input.clone()),
                                    cx,
                                );
                                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                                    // Pass 1: paint merged contiguous backgrounds first so adjacent
                                    // cells never leave hairline gaps or clip neighboring glyphs.
                                    for span in bg_spans {
                                        let origin = bounds.origin + point(
                                            cell_width * span.start_col as f32,
                                            cell_height * span.row as f32,
                                        );
                                        let width = cell_width * span.width_in_cells;
                                        window.paint_quad(fill(
                                            Bounds::new(origin, size(width, cell_height)),
                                            span.color,
                                        ));
                                    }
                                    // Pass 2: paint row-batched segments (with force_width = cell_width
                                    // hitting GPUI's LineLayoutCache) and centered wide/combining cells.
                                    for seg in segments {
                                        let origin = bounds.origin + point(
                                            cell_width * seg.start_col as f32,
                                            cell_height * seg.row as f32,
                                        );
                                        if let Some(width_in_cells) = seg.single_cell_width {
                                            let width = cell_width * width_in_cells;
                                            let line = window.text_system().shape_line(
                                                seg.text,
                                                font_size,
                                                &seg.runs,
                                                None,
                                            );
                                            let _ = line.paint(
                                                origin,
                                                cell_height,
                                                TextAlign::Center,
                                                Some(width),
                                                window,
                                                cx,
                                            );
                                        } else {
                                            let line = window.text_system().shape_line(
                                                seg.text,
                                                font_size,
                                                &seg.runs,
                                                Some(cell_width),
                                            );
                                            let _ = line.paint(
                                                origin,
                                                cell_height,
                                                TextAlign::Left,
                                                None,
                                                window,
                                                cx,
                                            );
                                        }
                                    }
                                });
                            },
                        )
                        .absolute()
                        .size_full(),
                    )
                    .when_some(cursor, |this, (row, col, shape)| {
                        let left = cell_width * col as f32;
                        let top = cell_height * row as f32;
                        let cursor = div().absolute().left(left).top(top);
                        let block_opacity = if theme_colors.dark { 0.52 } else { 0.36 };
                        let cursor = match (shape, focused) {
                            (_, false) => cursor
                                .w(cell_width)
                                .h(cell_height)
                                .border_1()
                                .border_color(theme.caret.opacity(0.55)),
                            (CursorShape::Beam, _) => {
                                cursor.w(px(1.5)).h(cell_height).bg(theme.caret)
                            }
                            (CursorShape::Underline, _) => cursor
                                .top(top + cell_height - px(1.5))
                                .w(cell_width)
                                .h(px(1.5))
                                .bg(theme.caret),
                            _ => cursor
                                .w(cell_width)
                                .h(cell_height)
                                .rounded(px(1.))
                                .bg(theme.caret.opacity(block_opacity)),
                        };
                        this.child(cursor)
                    })
                    .when_some(fallback_cursor, |this, (row, col)| {
                        let left = cell_width * col as f32;
                        let top = cell_height * row as f32;
                        this.child(
                            div()
                                .absolute()
                                .left(left)
                                .top(top)
                                .h(cell_height)
                                .bg(theme.background)
                                .text_color(theme.foreground)
                                .border_b_1()
                                .border_color(theme.caret)
                                .whitespace_nowrap()
                                .child(marked_text),
                        )
                    })
                    .when_some(hovered_hint, |this, (first_row, last_row, first_col, url)| {
                        let hint_height = px(24.);
                        let gap = px(4.);
                        let top = if first_row > 0 {
                            (cell_height * first_row as f32 - hint_height - gap).max(px(2.))
                        } else {
                            cell_height * (last_row + 1) as f32 + gap
                        };
                        let max_left = (self.bounds.size.width - px(260.)).max(px(0.));
                        let left = (cell_width * first_col as f32).min(max_left);
                        let action_label = if cfg!(target_os = "macos") {
                            crate::i18n::t("⌘ + Click to open in Browser")
                        } else {
                            crate::i18n::t("Ctrl + Click to open in Browser")
                        };
                        this.child(
                            div()
                                .absolute()
                                .left(left)
                                .top(top)
                                .h(hint_height)
                                .max_w(px(420.))
                                .px_2()
                                .rounded(px(6.))
                                .bg(theme.popover)
                                .border_1()
                                .border_color(if link_active { theme.primary.opacity(0.6) } else { theme.border })
                                .shadow_md()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .font_family(theme.font_family.clone())
                                .text_size(px(11.5))
                                .line_height(px(16.))
                                .child(
                                    div()
                                        .flex_none()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(if link_active { theme.primary } else { theme.foreground })
                                        .child(action_label),
                                )
                                .when_some(device_label.clone(), |pill, device| {
                                    pill.child(
                                        div()
                                            .flex_none()
                                            .text_color(theme.muted_foreground)
                                            .child(format!("· {device}")),
                                    )
                                })
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(theme.muted_foreground)
                                        .child(url),
                                ),
                        )
                    })
                    .when(self.reconnecting && !self.exited, |this| {
                        this.child(
                            div()
                                .absolute()
                                .bottom_1()
                                .right_2()
                                .px_2()
                                .py(px(2.))
                                .rounded(px(6.))
                                .bg(theme.popover.opacity(0.92))
                                .border_1()
                                .border_color(theme.warning.opacity(0.45))
                                .font_family(theme.font_family.clone())
                                .text_size(px(11.))
                                .line_height(px(15.))
                                .text_color(theme.warning)
                                .child(crate::i18n::t("Reconnecting…")),
                        )
                    })
                    .when(self.exited, |this| {
                        this.child(
                            div()
                                .absolute()
                                .bottom_0()
                                .right_0()
                                .px_2()
                                .text_color(theme.muted_foreground)
                                .child(crate::i18n::t("[process exited]")),
                        )
                    }),
            )
    }
}

const MAX_SCROLL_EVENTS_PER_TICK: usize = 100;
const MAX_LINK_WRAP_LINES: usize = 8;

fn link_modifier_active(modifiers: &Modifiers) -> bool {
    #[cfg(target_os = "macos")]
    {
        modifiers.platform && !modifiers.control && !modifiers.alt
    }
    #[cfg(not(target_os = "macos"))]
    {
        modifiers.control && !modifiers.platform && !modifiers.alt
    }
}

struct LogicalCell {
    byte_start: usize,
    byte_end: usize,
    grid_line: i32,
    col: usize,
    width: usize,
}

fn spans_from_cells(
    cells: &[LogicalCell],
    display_offset: i32,
    visible_lines: usize,
) -> Vec<(usize, usize, usize)> {
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    for cell in cells {
        let row = cell.grid_line + display_offset;
        if row < 0 || row as usize >= visible_lines {
            continue;
        }
        let row_u = row as usize;
        let start = cell.col;
        let end = cell.col + cell.width;
        if let Some(last) = spans.last_mut()
            && last.0 == row_u
            && last.2 == start
        {
            last.2 = end;
        } else {
            spans.push((row_u, start, end));
        }
    }
    spans
}

fn validate_web_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    match parsed.host()? {
        url::Host::Domain(domain) => {
            if domain.is_empty() {
                return None;
            }
            if !domain.eq_ignore_ascii_case("localhost")
                && !domain.contains('.')
                && parsed.port().is_none()
            {
                return None;
            }
        }
        url::Host::Ipv4(_) | url::Host::Ipv6(_) => {}
    }
    Some(trimmed.to_string())
}

fn is_url_stop_char(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(
            ch,
            '<' | '>' | '"' | '\'' | '`' | '{' | '}' | '|' | '\\' | '^'
                | '\u{3000}'..='\u{303F}'
                | '\u{FF00}'..='\u{FFEF}'
                | '\u{2500}'..='\u{259F}'
        )
}

fn trim_url_end(raw: &str) -> &str {
    let mut s = raw;
    loop {
        let Some(last) = s.chars().last() else {
            break;
        };
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | '`' | '>' => true,
            ')' => {
                let open = s.bytes().filter(|&b| b == b'(').count();
                let close = s.bytes().filter(|&b| b == b')').count();
                close > open
            }
            ']' => {
                let open = s.bytes().filter(|&b| b == b'[').count();
                let close = s.bytes().filter(|&b| b == b']').count();
                close > open
            }
            '}' => {
                let open = s.bytes().filter(|&b| b == b'{').count();
                let close = s.bytes().filter(|&b| b == b'}').count();
                close > open
            }
            _ => false,
        };
        if strip {
            s = &s[..s.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    s
}

fn find_url_at_byte(text: &str, target_byte: usize) -> Option<(usize, usize, String)> {
    if target_byte >= text.len() {
        return None;
    }

    // Pass 1: explicit `http://` or `https://` URLs.
    let mut scan = 0usize;
    while scan < text.len() {
        let rest = &text[scan..];
        let Some(rel) = rest
            .as_bytes()
            .windows(7)
            .position(|w| w.eq_ignore_ascii_case(b"http://") || w.eq_ignore_ascii_case(b"https:/"))
        else {
            break;
        };
        let start = scan + rel;
        let tail = &text[start..];
        let scheme_len = if tail.len() >= 8 && tail.as_bytes()[..8].eq_ignore_ascii_case(b"https://") {
            8
        } else if tail.len() >= 7 && tail.as_bytes()[..7].eq_ignore_ascii_case(b"http://") {
            7
        } else {
            scan = start + 1;
            continue;
        };
        if start > 0 {
            let prev = text[..start].chars().last().unwrap_or(' ');
            if prev.is_ascii_alphanumeric() {
                scan = start + scheme_len;
                continue;
            }
        }
        let body_start = start + scheme_len;
        let mut end = text.len();
        for (offset, ch) in text[body_start..].char_indices() {
            if is_url_stop_char(ch) {
                end = body_start + offset;
                break;
            }
        }
        let candidate = trim_url_end(&text[start..end]);
        let trimmed_end = start + candidate.len();
        if trimmed_end > body_start
            && start <= target_byte
            && target_byte < trimmed_end
            && let Some(url) = validate_web_url(candidate)
        {
            return Some((start, trimmed_end, url));
        }
        scan = trimmed_end.max(body_start);
    }

    // Pass 2: scheme-less local dev-server URLs (`localhost:18955`, `127.0.0.1:3000/app`,
    // `0.0.0.0:8000`, `[::1]:5173`, `[::]:3000`).
    const LOCAL_PREFIXES: &[&str] = &["localhost:", "127.0.0.1:", "0.0.0.0:", "[::1]:", "[::]:"];
    for (idx, _) in text.char_indices() {
        let tail = &text[idx..];
        let Some(prefix_len) = LOCAL_PREFIXES.iter().find_map(|p| {
            (tail.len() > p.len() && tail.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes()))
                .then_some(p.len())
        }) else {
            continue;
        };
        if idx > 0 {
            let prev = text[..idx].chars().last().unwrap_or(' ');
            if prev.is_ascii_alphanumeric() || matches!(prev, '_' | '.' | '/' | '@' | ':') {
                continue;
            }
        }
        let after_colon = &tail[prefix_len..];
        let port_digits = after_colon
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if port_digits == 0 || port_digits > 5 {
            continue;
        }
        let Ok(port) = after_colon[..port_digits].parse::<u16>() else {
            continue;
        };
        if port == 0 {
            continue;
        }
        if let Some(next_ch) = after_colon[port_digits..].chars().next()
            && !is_url_stop_char(next_ch)
            && !matches!(
                next_ch,
                '/' | '?' | '#' | ')' | ']' | '}' | '.' | ',' | ';' | ':' | '!' | '\'' | '"'
            )
        {
            continue;
        }
        let mut end = idx + prefix_len + port_digits;
        if let Some(next_ch) = text[end..].chars().next()
            && matches!(next_ch, '/' | '?' | '#')
        {
            let path_start = end;
            end = text.len();
            for (offset, ch) in text[path_start..].char_indices() {
                if is_url_stop_char(ch) {
                    end = path_start + offset;
                    break;
                }
            }
        }
        let candidate = trim_url_end(&text[idx..end]);
        let trimmed_end = idx + candidate.len();
        if idx <= target_byte && target_byte < trimmed_end {
            let with_scheme = format!("http://{candidate}");
            if let Some(url) = validate_web_url(&with_scheme) {
                return Some((idx, trimmed_end, url));
            }
        }
    }

    None
}

fn detect_link_in_term<T>(
    term: &Term<T>,
    size: TermSize,
    point: GridPoint,
) -> Option<TerminalLinkMatch> {
    let grid = term.grid();
    let columns = grid.columns();
    if columns == 0 || size.lines == 0 {
        return None;
    }
    let topmost = grid.topmost_line().0;
    let bottommost = grid.bottommost_line().0;
    if point.line.0 < topmost || point.line.0 > bottommost {
        return None;
    }
    let last_col = Column(columns - 1);
    let mut start_line = point.line.0;
    for _ in 0..MAX_LINK_WRAP_LINES {
        if start_line <= topmost {
            break;
        }
        if grid[Line(start_line - 1)][last_col]
            .flags
            .contains(Flags::WRAPLINE)
        {
            start_line -= 1;
        } else {
            break;
        }
    }
    let mut end_line = point.line.0;
    for _ in 0..MAX_LINK_WRAP_LINES {
        if end_line >= bottommost {
            break;
        }
        if grid[Line(end_line)][last_col]
            .flags
            .contains(Flags::WRAPLINE)
        {
            end_line += 1;
        } else {
            break;
        }
    }

    let mut text = String::with_capacity(((end_line - start_line + 1) as usize) * columns);
    let mut cells: Vec<LogicalCell> = Vec::with_capacity(((end_line - start_line + 1) as usize) * columns);
    let mut hovered_idx: Option<usize> = None;

    for line_idx in start_line..=end_line {
        let row = &grid[Line(line_idx)];
        for col in 0..columns {
            let cell = &row[Column(col)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let width = if cell.flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
            let ch = if cell.flags.contains(Flags::HIDDEN) || cell.c == '\0' {
                ' '
            } else {
                cell.c
            };
            let byte_start = text.len();
            text.push(ch);
            let byte_end = text.len();
            if line_idx == point.line.0 && point.column.0 >= col && point.column.0 < col + width {
                hovered_idx = Some(cells.len());
            }
            cells.push(LogicalCell {
                byte_start,
                byte_end,
                grid_line: line_idx,
                col,
                width,
            });
        }
    }

    let hovered_idx = hovered_idx?;
    let display_offset = grid.display_offset() as i32;

    // Priority 1: explicit OSC 8 hyperlink attached to the hovered cell.
    let hovered_cell_info = &cells[hovered_idx];
    if let Some(hyperlink) = grid[Line(hovered_cell_info.grid_line)][Column(hovered_cell_info.col)].hyperlink()
        && let Some(url) = validate_web_url(hyperlink.uri())
    {
        let mut lo = hovered_idx;
        while lo > 0 {
            let prev = &cells[lo - 1];
            if grid[Line(prev.grid_line)][Column(prev.col)]
                .hyperlink()
                .is_some_and(|h| h == hyperlink)
            {
                lo -= 1;
            } else {
                break;
            }
        }
        let mut hi = hovered_idx + 1;
        while hi < cells.len() {
            let next = &cells[hi];
            if grid[Line(next.grid_line)][Column(next.col)]
                .hyperlink()
                .is_some_and(|h| h == hyperlink)
            {
                hi += 1;
            } else {
                break;
            }
        }
        let spans = spans_from_cells(&cells[lo..hi], display_offset, size.lines);
        if !spans.is_empty() {
            return Some(TerminalLinkMatch { url, spans });
        }
    }

    // Priority 2: URL text detected on the logical line.
    let target_byte = cells[hovered_idx].byte_start;
    let (url_start, url_end, url) = find_url_at_byte(&text, target_byte)?;
    let matched: Vec<LogicalCell> = cells
        .into_iter()
        .filter(|c| c.byte_start < url_end && c.byte_end > url_start)
        .collect();
    let spans = spans_from_cells(&matched, display_offset, size.lines);
    if spans.is_empty() {
        return None;
    }
    Some(TerminalLinkMatch { url, spans })
}

#[derive(Debug, PartialEq, Eq)]
enum ScrollAction {
    Write(Vec<u8>),
    DisplayDelta(i32),
    None,
}

fn mouse_button_code(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        _ => None,
    }
}

fn mouse_modifier_bits(modifiers: &Modifiers) -> u8 {
    let mut bits = 0u8;
    if modifiers.shift {
        bits |= 4;
    }
    if modifiers.alt {
        bits |= 8;
    }
    if modifiers.control {
        bits |= 16;
    }
    bits
}

fn encode_mouse_report(
    mode: TermMode,
    button: u8,
    col: usize,
    row: usize,
    pressed: bool,
    modifiers: &Modifiers,
) -> Option<Vec<u8>> {
    let mods = mouse_modifier_bits(modifiers);
    if mode.contains(TermMode::SGR_MOUSE) {
        let cb = button | mods;
        let cx = col + 1;
        let cy = row + 1;
        let suffix = if pressed { 'M' } else { 'm' };
        return Some(format!("\x1b[<{cb};{cx};{cy}{suffix}").into_bytes());
    }

    let cb = (if pressed { button } else { 3 }) | mods;

    if mode.contains(TermMode::UTF8_MOUSE) {
        if col >= 2015 || row >= 2015 {
            return None;
        }
        let mut out = Vec::with_capacity(9);
        out.extend_from_slice(b"\x1b[M");
        let push_utf8_coord = |out: &mut Vec<u8>, v: u32| {
            let ch = char::from_u32(v).unwrap_or(' ');
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        };
        push_utf8_coord(&mut out, cb as u32 + 32);
        push_utf8_coord(&mut out, col as u32 + 33);
        push_utf8_coord(&mut out, row as u32 + 33);
        return Some(out);
    }

    if col >= 223 || row >= 223 {
        return None;
    }
    Some(vec![
        0x1b,
        b'[',
        b'M',
        cb.saturating_add(32),
        (col as u8) + 33,
        (row as u8) + 33,
    ])
}

fn accumulate_scroll_steps(remainder: &mut f32, step: f32) -> i32 {
    if step == 0.0 || !step.is_finite() {
        return 0;
    }
    if *remainder != 0.0 && remainder.signum() != step.signum() {
        *remainder = 0.0;
    }
    *remainder += step;
    let whole = remainder.trunc() as i32;
    *remainder -= whole as f32;
    whole
}

fn resolve_scroll_action(
    mode: TermMode,
    lines: i32,
    cols: i32,
    cell: (usize, usize),
    modifiers: &Modifiers,
) -> ScrollAction {
    // Programs that opted into mouse reporting (Codex, Claude Code fullscreen,
    // OpenCode, Gemini CLI, vim, tmux, etc.) expect mouse wheel events rather
    // than synthesized Up/Down arrows (which cycle prompt input history).
    if mode.intersects(TermMode::MOUSE_MODE) && !modifiers.shift {
        let (button, count) = if lines != 0 {
            (if lines > 0 { 64 } else { 65 }, lines.unsigned_abs() as usize)
        } else if cols != 0 {
            (if cols > 0 { 66 } else { 67 }, cols.unsigned_abs() as usize)
        } else {
            return ScrollAction::None;
        };
        if let Some(one) = encode_mouse_report(mode, button, cell.0, cell.1, true, modifiers) {
            let count = count.min(MAX_SCROLL_EVENTS_PER_TICK);
            let mut out = Vec::with_capacity(one.len() * count);
            for _ in 0..count {
                out.extend_from_slice(&one);
            }
            return ScrollAction::Write(out);
        }
        return ScrollAction::None;
    }

    if mode.contains(TermMode::ALT_SCREEN) {
        // Alternate scroll mode (DECSET 1007): translate wheel ticks into arrow
        // keys for pagers like `less` when mouse reporting is off.
        if mode.contains(TermMode::ALTERNATE_SCROLL) && !modifiers.shift && lines != 0 {
            let key: &[u8] = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            let count = (lines.unsigned_abs() as usize).min(MAX_SCROLL_EVENTS_PER_TICK);
            return ScrollAction::Write(key.repeat(count));
        }
        return ScrollAction::None;
    }

    if lines != 0 {
        ScrollAction::DisplayDelta(lines)
    } else {
        ScrollAction::None
    }
}

fn keystroke_to_bytes(keystroke: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let mods = &keystroke.modifiers;
    if mods.platform || mods.function && keystroke.key.len() == 1 {
        // Leave cmd shortcuts to the app.
        return None;
    }
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let modifier_param = 1
        + (mods.shift as u8)
        + (mods.alt as u8) * 2
        + (mods.control as u8) * 4;

    let csi = |final_byte: char, app: bool| -> Vec<u8> {
        if modifier_param > 1 {
            format!("\x1b[1;{modifier_param}{final_byte}").into_bytes()
        } else if app {
            format!("\x1bO{final_byte}").into_bytes()
        } else {
            format!("\x1b[{final_byte}").into_bytes()
        }
    };
    let tilde = |code: u8| -> Vec<u8> {
        if modifier_param > 1 {
            format!("\x1b[{code};{modifier_param}~").into_bytes()
        } else {
            format!("\x1b[{code}~").into_bytes()
        }
    };

    let bytes = match keystroke.key.as_str() {
        "enter" => {
            if mods.alt {
                b"\x1b\r".to_vec()
            } else {
                b"\r".to_vec()
            }
        }
        "backspace" => {
            if mods.control {
                b"\x08".to_vec()
            } else if mods.alt {
                b"\x1b\x7f".to_vec()
            } else {
                b"\x7f".to_vec()
            }
        }
        "tab" if mods.shift => b"\x1b[Z".to_vec(),
        "tab" => b"\t".to_vec(),
        "escape" => b"\x1b".to_vec(),
        "up" => csi('A', app_cursor),
        "down" => csi('B', app_cursor),
        "right" => csi('C', app_cursor),
        "left" => csi('D', app_cursor),
        "home" => csi('H', app_cursor),
        "end" => csi('F', app_cursor),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => csi('P', true),
        "f2" => csi('Q', true),
        "f3" => csi('R', true),
        "f4" => csi('S', true),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        "space" if mods.control => vec![0],
        key if mods.control => {
            let ch = key.chars().next()?;
            if key.chars().count() != 1 {
                return None;
            }
            let byte = match ch.to_ascii_lowercase() {
                c @ 'a'..='z' => c as u8 - b'a' + 1,
                '@' | '2' => 0,
                '[' | '3' => 0x1b,
                '\\' | '4' => 0x1c,
                ']' | '5' => 0x1d,
                '^' | '6' => 0x1e,
                '_' | '-' | '7' => 0x1f,
                '8' => 0x7f,
                _ => return None,
            };
            if mods.alt {
                vec![0x1b, byte]
            } else {
                vec![byte]
            }
        }
        key => {
            if mods.alt {
                // Treat option as meta, like most terminals configured for shells.
                let base = if key == "space" { " " } else { key };
                let mut bytes = vec![0x1b];
                bytes.extend_from_slice(base.as_bytes());
                bytes
            } else {
                // Plain printable keys go through GPUI's EntityInputHandler so
                // CJK IME composition, full-width punctuation, and dead keys work.
                return None;
            }
        }
    };
    Some(bytes)
}

fn rgb_to_hsla(color: Rgb) -> Hsla {
    Rgba {
        r: color.r as f32 / 255.,
        g: color.g as f32 / 255.,
        b: color.b as f32 / 255.,
        a: 1.,
    }
    .into()
}

fn hsla_to_rgb(color: Hsla) -> Rgb {
    let rgba: Rgba = color.into();
    Rgb {
        r: (rgba.r.clamp(0., 1.) * 255.).round() as u8,
        g: (rgba.g.clamp(0., 1.) * 255.).round() as u8,
        b: (rgba.b.clamp(0., 1.) * 255.).round() as u8,
    }
}

fn resolve_color(color: AnsiColor, colors: &Colors, foreground: bool, theme: TermThemeColors) -> Hsla {
    let index = match color {
        AnsiColor::Spec(rgb) => return rgb_to_hsla(rgb),
        AnsiColor::Indexed(index) => index as usize,
        AnsiColor::Named(named) => match named {
            NamedColor::Foreground if foreground => return theme.fg,
            NamedColor::Foreground => return theme.bg,
            NamedColor::Background => return theme.bg,
            NamedColor::BrightForeground => return theme.fg,
            NamedColor::DimForeground => return theme.fg.opacity(if theme.dark { 0.66 } else { 0.62 }),
            NamedColor::Cursor => return theme.cursor,
            other => other as usize,
        },
    };
    rgb_to_hsla(colors[index].unwrap_or_else(|| default_rgb(index, theme)))
}

/// Theme-aware 16-color ANSI palette (crisp GitHub/Rex-like light palette on
/// light themes, calm One-Dark-like palette on dark themes) + xterm 256-color cube.
fn default_rgb(index: usize, theme: TermThemeColors) -> Rgb {
    const ANSI_DARK: [(u8, u8, u8); 16] = [
        (0x1f, 0x23, 0x29),
        (0xe0, 0x6c, 0x75),
        (0x56, 0xc2, 0x71),
        (0xe5, 0xc0, 0x7b),
        (0x61, 0xaf, 0xef),
        (0xc6, 0x78, 0xdd),
        (0x56, 0xb6, 0xc2),
        (0xd4, 0xd8, 0xe0),
        (0x70, 0x78, 0x85),
        (0xf2, 0x77, 0x7a),
        (0x73, 0xd9, 0x8c),
        (0xf0, 0xd1, 0x8a),
        (0x7c, 0xc0, 0xf7),
        (0xd8, 0x91, 0xed),
        (0x70, 0xc9, 0xd4),
        (0xf5, 0xf7, 0xfa),
    ];
    const ANSI_LIGHT: [(u8, u8, u8); 16] = [
        (0x1f, 0x23, 0x28),
        (0xcf, 0x22, 0x2e),
        (0x11, 0x63, 0x29),
        (0x9a, 0x67, 0x00),
        (0x09, 0x69, 0xda),
        (0x82, 0x50, 0xdf),
        (0x1b, 0x7c, 0x83),
        (0x57, 0x60, 0x6a),
        (0x6e, 0x77, 0x81),
        (0xa4, 0x0e, 0x26),
        (0x1a, 0x7f, 0x37),
        (0x7d, 0x4e, 0x00),
        (0x21, 0x8b, 0xff),
        (0xa4, 0x75, 0xf9),
        (0x31, 0x92, 0xaa),
        (0x24, 0x29, 0x2f),
    ];
    let ansi = if theme.dark { &ANSI_DARK } else { &ANSI_LIGHT };
    let (r, g, b) = match index {
        0..=15 => crate::style::ansi(index).unwrap_or(ansi[index]),
        16..=231 => {
            let i = index - 16;
            let level = |v: usize| if v == 0 { 0 } else { (v * 40 + 55) as u8 };
            (level(i / 36), level((i / 6) % 6), level(i % 6))
        }
        232..=255 => {
            let v = (8 + (index - 232) * 10) as u8;
            (v, v, v)
        }
        i if i == NamedColor::Foreground as usize || i == NamedColor::BrightForeground as usize => {
            let rgb = hsla_to_rgb(theme.fg);
            (rgb.r, rgb.g, rgb.b)
        }
        i if i == NamedColor::Background as usize => {
            let rgb = hsla_to_rgb(theme.bg);
            (rgb.r, rgb.g, rgb.b)
        }
        i if i == NamedColor::Cursor as usize => {
            let rgb = hsla_to_rgb(theme.cursor);
            (rgb.r, rgb.g, rgb.b)
        }
        // Dim variants of the named colors.
        i if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) => {
            let (r, g, b) = crate::style::ansi(i - NamedColor::DimBlack as usize)
                .unwrap_or(ansi[i - NamedColor::DimBlack as usize]);
            if theme.dark {
                ((r as f32 * 0.66) as u8, (g as f32 * 0.66) as u8, (b as f32 * 0.66) as u8)
            } else {
                let bg = hsla_to_rgb(theme.bg);
                let blend = |c: u8, bg_c: u8| ((c as f32 * 0.65) + (bg_c as f32 * 0.35)) as u8;
                (blend(r, bg.r), blend(g, bg.g), blend(b, bg.b))
            }
        }
        i if i == NamedColor::DimForeground as usize => {
            let fg = hsla_to_rgb(theme.fg);
            let bg = hsla_to_rgb(theme.bg);
            let blend = |c: u8, bg_c: u8| ((c as f32 * 0.65) + (bg_c as f32 * 0.35)) as u8;
            (blend(fg.r, bg.r), blend(fg.g, bg.g), blend(fg.b, bg.b))
        }
        _ => {
            let rgb = hsla_to_rgb(theme.fg);
            (rgb.r, rgb.g, rgb.b)
        }
    };
    Rgb { r, g, b }
}

#[cfg(all(test, unix))]
mod remote_tests {
    use super::*;

    fn screen(term: &FairMutex<Term<Listener>>) -> String {
        let term = term.lock();
        let mut text = String::new();
        for indexed in term.renderable_content().display_iter {
            if indexed.point.column.0 == 0 {
                text.push('\n');
            }
            text.push(indexed.cell.c);
        }
        text
    }

    /// The view's side of a remote shell, against this machine's shell
    /// service: what is typed runs there and what it prints shows here.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_remote_shell_draws_into_the_terminal() {
        let cwd = std::env::temp_dir().canonicalize().unwrap();
        let size = TermSize { columns: 100, lines: 30, cell_width: px(8.), cell_height: px(16.) };
        let (tx, mut events) = mpsc::unbounded();
        let listener = Listener::new(tx);
        let term = Arc::new(FairMutex::new(Term::new(term::Config::default(), &size, listener.clone())));
        let (to_remote, from_view) = tokio::sync::mpsc::unbounded_channel();
        let connect = async {
            let url = crate::pty_host::server_url().await?;
            let (ws, _) = tokio_tungstenite::connect_async(url.as_str()).await?;
            anyhow::Ok(Box::new(ws) as crate::remote::Ws)
        };
        let task = tokio::spawn(run_remote(
            connect,
            "mini".into(),
            std::future::ready(Ok(Some(cwd.clone()))),
            None,
            None,
            size,
            term.clone(),
            listener,
            None,
            from_view,
        ));

        to_remote.send(RemoteMsg::Resize { cols: 100, rows: 30 }).unwrap();
        to_remote.send(RemoteMsg::Input(b"pwd; echo remote-$((40+2))\r".to_vec())).unwrap();
        let drawn = async {
            while !screen(&term).contains("remote-42") {
                events.next().await.expect("the shell is still there");
            }
            let contents = screen(&term);
            assert!(contents.contains(cwd.to_str().unwrap()), "{contents}");
            to_remote.send(RemoteMsg::Input(b"exit\r".to_vec())).unwrap();
            while !matches!(events.next().await, Some(TermEvent::Exit)) {}
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), drawn).await.expect("the shell answers in time");
        task.await.unwrap();
    }

    /// A device that cannot be reached says so in the terminal.
    #[tokio::test]
    async fn a_refused_connection_is_explained() {
        let size = TermSize { columns: 100, lines: 30, cell_width: px(8.), cell_height: px(16.) };
        let (tx, mut events) = mpsc::unbounded();
        let listener = Listener::new(tx);
        let term = Arc::new(FairMutex::new(Term::new(term::Config::default(), &size, listener.clone())));
        let (_to_remote, from_view) = tokio::sync::mpsc::unbounded_channel();
        let connect = async { Err(anyhow::anyhow!("unknown service 'codeany.pty'")) };
        run_remote(
            connect,
            "mini".into(),
            std::future::ready(Ok(None)),
            None,
            None,
            size,
            term.clone(),
            listener,
            None,
            from_view,
        )
        .await;
        let mut exited = false;
        while let Ok(event) = events.try_recv() {
            exited |= matches!(event, TermEvent::Exit);
        }
        assert!(exited);
        let text = screen(&term);
        assert!(text.contains("mini") && text.contains("unknown service"), "{text}");
        assert!(text.contains("Update CodeAny"), "{text}");
    }

    /// When a remote mux WebSocket goes half-open (stops replying without
    /// closing), keepalive probing tears it down, signals `reconnecting`,
    /// auto-reconnects, and resumes delivering input.
    #[tokio::test(flavor = "multi_thread")]
    async fn mux_reconnects_automatically_when_remote_socket_goes_half_open() {
        use std::sync::atomic::AtomicUsize;

        let size = TermSize { columns: 80, lines: 24, cell_width: px(8.), cell_height: px(16.) };
        let (tx, mut events) = mpsc::unbounded();
        let (meta_tx, _meta_rx) = mpsc::unbounded();
        let (reconnecting_tx, mut reconnecting_rx) = mpsc::unbounded();
        let listener = Listener::new(tx);
        let wakeup_pending = listener.wakeup_pending.clone();
        let term = Arc::new(FairMutex::new(Term::new(term::Config::default(), &size, listener.clone())));
        let (to_remote, from_view) = tokio::sync::mpsc::unbounded_channel();

        let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let attempts = Arc::new(AtomicUsize::new(0));
        let hold_dead_server = Arc::new(tokio::sync::Mutex::new(Vec::new()));

        let keepalive = RemoteKeepalive {
            ping_interval: Duration::from_millis(60),
            input_probe_after: Duration::from_millis(30),
            pong_timeout: Duration::from_millis(80),
            idle_timeout: Duration::from_millis(250),
            write_timeout: Duration::from_secs(2),
            connect_timeout: Duration::from_secs(2),
        };

        let attempts_c = attempts.clone();
        let hold_c = hold_dead_server.clone();
        let input_tx_c = input_tx.clone();
        let task = tokio::spawn(run_mux_with_connector(
            Some("mini".into()),
            "mini".into(),
            "sess-half-open".into(),
            None,
            false,
            size,
            term.clone(),
            listener,
            meta_tx,
            reconnecting_tx,
            from_view,
            keepalive,
            move || {
                let attempt = attempts_c.fetch_add(1, Ordering::SeqCst);
                let hold = hold_c.clone();
                let input_tx = input_tx_c.clone();
                async move {
                    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
                    let (server_res, client_res) = tokio::join!(
                        tokio_tungstenite::accept_async(server_io),
                        tokio_tungstenite::client_async("ws://mini/codeany.pty", client_io),
                    );
                    let mut server_ws = server_res?;
                    let (client_ws, _) = client_res?;

                    if attempt == 0 {
                        // First leg: answer attach + initial output, then go completely silent
                        // without closing (simulating a half-open NAT/relay socket).
                        tokio::spawn(async move {
                            let _ = server_ws.next().await;
                            let _ = server_ws
                                .send(Message::Text(r#"{"ok":true,"reattached":false,"exited":false}"#.into()))
                                .await;
                            let _ = server_ws
                                .send(Message::Binary(b"before-freeze\r\n".to_vec().into()))
                                .await;
                            // Keep server handle alive without polling so no Close or Pong is ever sent.
                            hold.lock().await.push(server_ws);
                        });
                    } else {
                        // Second leg: healthy server that replies Pong to Ping and echoes binary input.
                        tokio::spawn(async move {
                            let _ = server_ws.next().await;
                            let _ = server_ws
                                .send(Message::Text(r#"{"ok":true,"reattached":true,"exited":false}"#.into()))
                                .await;
                            let _ = server_ws
                                .send(Message::Binary(b"after-reconnect\r\n".to_vec().into()))
                                .await;
                            while let Some(Ok(msg)) = server_ws.next().await {
                                match msg {
                                    Message::Binary(bytes) => {
                                        let _ = input_tx.send(bytes.to_vec());
                                        let _ = server_ws.send(Message::Binary(bytes)).await;
                                    }
                                    Message::Ping(data) => {
                                        let _ = server_ws.send(Message::Pong(data)).await;
                                    }
                                    Message::Close(_) => break,
                                    _ => {}
                                }
                            }
                        });
                    }

                    Ok(Box::new(client_ws) as crate::remote::Ws)
                }
            },
        ));

        to_remote.send(RemoteMsg::Resize { cols: 80, rows: 24 }).unwrap();

        let flow = async {
            while !screen(&term).contains("before-freeze") {
                events.next().await.expect("initial output arrives");
                wakeup_pending.store(false, Ordering::Release);
            }
            // Wait for keepalive to detect the half-open socket and reconnect.
            let mut saw_reconnecting_true = false;
            let mut saw_reconnecting_false = false;
            while !saw_reconnecting_false {
                if let Some(state) = reconnecting_rx.next().await {
                    if state {
                        saw_reconnecting_true = true;
                    } else if saw_reconnecting_true {
                        saw_reconnecting_false = true;
                    }
                }
            }
            while !screen(&term).contains("after-reconnect") {
                wakeup_pending.store(false, Ordering::Release);
                if screen(&term).contains("after-reconnect") {
                    break;
                }
                events.next().await.expect("reconnected output arrives");
            }
            // Input after reconnect must reach the remote PTY immediately.
            to_remote.send(RemoteMsg::Input(b"alive-input".to_vec())).unwrap();
            let got = input_rx.recv().await.expect("remote receives post-reconnect input");
            assert_eq!(got, b"alive-input");
        };

        tokio::time::timeout(Duration::from_secs(10), flow)
            .await
            .expect("half-open remote mux socket recovers automatically");

        drop(to_remote);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wait_for_reconnect_wakes_early_on_user_input() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cols = 80;
        let mut rows = 24;
        let mut measured = true;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(450)).await;
            let _ = tx.send(RemoteMsg::Input(b"x".to_vec()));
        });
        let started = Instant::now();
        let woke = wait_for_reconnect(&mut rx, &mut cols, &mut rows, &mut measured, 5_000).await;
        assert_eq!(woke, Some(true));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

#[cfg(test)]
mod shell_command_tests {
    use std::path::PathBuf;

    use alacritty_terminal::{
        Term,
        event::VoidListener,
        grid::Dimensions as _,
        index::{Column, Line, Point as GridPoint},
        term::{self, TermMode},
        vte::ansi::{NamedColor, Processor, Rgb},
    };
    use gpui_kit::{Keystroke, Modifiers, px, rgb};

    use super::{
        InitialResize, RemoteMsg, ReplayPlan, ScrollAction, TermSize, TermThemeColors,
        accumulate_scroll_steps, apply_replay, default_rgb, detect_link_in_term,
        encode_mouse_report, find_url_at_byte, format_pasted_paths, keystroke_to_bytes,
        line_height, parse_replay_plan, resolve_scroll_action, shell_command_for,
        terminal_font_size, utf16_to_utf8_offset, utf8_to_utf16_offset, wait_initial_resize,
    };

    #[cfg(not(windows))]
    #[test]
    fn quotes_the_program_and_sets_env() {
        let env = vec![("API_KEY".to_string(), "it's".to_string())];
        assert_eq!(
            shell_command_for(None, "/opt/my agent/codex", &["login"], &env),
            r"API_KEY='it'\''s' '/opt/my agent/codex' login"
        );
        assert_eq!(shell_command_for(None, "/usr/bin/agy", &[], &[]), "'/usr/bin/agy'");
    }

    #[test]
    fn printable_keys_defer_to_ime_while_control_and_special_keys_emit_bytes() {
        let mode = TermMode::empty();
        // Plain printable characters defer to EntityInputHandler (IME).
        assert_eq!(
            keystroke_to_bytes(&Keystroke { key: "a".into(), key_char: Some("a".into()), modifiers: Modifiers::default() }, mode),
            None
        );
        assert_eq!(
            keystroke_to_bytes(&Keystroke { key: "space".into(), key_char: Some(" ".into()), modifiers: Modifiers::default() }, mode),
            None
        );
        // Control / Alt / special keys emit terminal escape sequences directly.
        assert_eq!(
            keystroke_to_bytes(&Keystroke { key: "c".into(), key_char: None, modifiers: Modifiers::control() }, mode),
            Some(vec![0x03])
        );
        assert_eq!(
            keystroke_to_bytes(&Keystroke { key: "v".into(), key_char: None, modifiers: Modifiers::control() }, mode),
            Some(vec![0x16])
        );
        assert_eq!(
            keystroke_to_bytes(&Keystroke { key: "b".into(), key_char: Some("∫".into()), modifiers: Modifiers::alt() }, mode),
            Some(b"\x1bb".to_vec())
        );
        assert_eq!(
            keystroke_to_bytes(&Keystroke { key: "enter".into(), key_char: None, modifiers: Modifiers::default() }, mode),
            Some(b"\r".to_vec())
        );
    }

    #[test]
    fn utf16_offset_conversion_handles_cjk_and_emoji() {
        let text = "你好😀世界";
        // '你'(1) '好'(1) '😀'(2) '世'(1) '界'(1) => total 6 UTF-16 code units
        assert_eq!(utf16_to_utf8_offset(text, 0), 0);
        assert_eq!(utf16_to_utf8_offset(text, 2), "你好".len());
        assert_eq!(utf16_to_utf8_offset(text, 4), "你好😀".len());
        assert_eq!(utf16_to_utf8_offset(text, 99), text.len());
        assert_eq!(utf8_to_utf16_offset(text, "你好😀".len()), 4);
    }

    #[cfg(not(windows))]
    #[test]
    fn pasted_paths_preserve_clean_paths_and_escape_spaces() {
        let clean = vec![PathBuf::from("/Users/idoubi/.codeany/images/paste-123.png")];
        assert_eq!(format_pasted_paths(&clean), "/Users/idoubi/.codeany/images/paste-123.png ");

        let spaced = vec![
            PathBuf::from("/Users/idoubi/Desktop/My Screen (1).png"),
            PathBuf::from("/tmp/a.jpg"),
        ];
        assert_eq!(
            format_pasted_paths(&spaced),
            r"/Users/idoubi/Desktop/My\ Screen\ \(1\).png /tmp/a.jpg "
        );
    }

    #[test]
    fn shell_command_for_quotes_posix_and_windows_remote_paths() {
        let posix = shell_command_for(
            Some("mini"),
            "/usr/local/bin/kiro-cli",
            &["login"],
            &[("FOO".into(), "a'b".into())],
        );
        assert_eq!(posix, r#"FOO='a'\''b' '/usr/local/bin/kiro-cli' login"#);

        let win = shell_command_for(
            Some("winbox"),
            r"C:\Users\u\AppData\Roaming\npm\codex.cmd",
            &["login"],
            &[("FOO".into(), "bar".into())],
        );
        assert_eq!(win, r"$env:FOO='bar'; & 'C:\Users\u\AppData\Roaming\npm\codex.cmd' login");
    }

    #[test]
    fn terminal_typography_scales_cleanly_for_monospace() {
        assert_eq!(terminal_font_size(px(14.)), px(12.5));
        assert_eq!(line_height(terminal_font_size(px(14.))), px(17.));
        assert_eq!(terminal_font_size(px(10.)), px(10.5));
        assert_eq!(terminal_font_size(px(24.)), px(18.));
    }

    #[test]
    fn default_rgb_reports_light_and_dark_theme_colors_for_osc_and_ansi() {
        let light = TermThemeColors {
            dark: false,
            fg: rgb(0x1c1c1f).into(),
            bg: rgb(0xffffff).into(),
            cursor: rgb(0x4955d8).into(),
        };
        let dark = TermThemeColors {
            dark: true,
            fg: rgb(0xececee).into(),
            bg: rgb(0x18181b).into(),
            cursor: rgb(0xc7c9ff).into(),
        };
        assert_eq!(default_rgb(NamedColor::Background as usize, light), Rgb { r: 0xff, g: 0xff, b: 0xff });
        assert_eq!(default_rgb(NamedColor::Background as usize, dark), Rgb { r: 0x18, g: 0x18, b: 0x1b });
        // Light yellow (index 3) is warm readable amber, not neon dark-mode yellow.
        assert_eq!(default_rgb(3, light), Rgb { r: 0x9a, g: 0x67, b: 0x00 });
        assert_ne!(default_rgb(3, light), default_rgb(3, dark));
    }

    #[tokio::test]
    async fn wait_initial_resize_captures_layout_size_and_buffers_early_input() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(RemoteMsg::Input(b"hi".to_vec())).unwrap();
        tx.send(RemoteMsg::Resize { cols: 128, rows: 40 }).unwrap();
        tx.send(RemoteMsg::Resize { cols: 132, rows: 42 }).unwrap();

        let mut cols = 80;
        let mut rows = 24;
        let mut pending = Vec::new();
        assert_eq!(
            wait_initial_resize(&mut rx, &mut cols, &mut rows, &mut pending, 150).await,
            InitialResize::Ready { measured: true }
        );
        assert_eq!((cols, rows), (132, 42));
        assert_eq!(pending, vec![b"hi".to_vec()]);
    }

    #[tokio::test]
    async fn wait_initial_resize_settles_transient_frames_and_reports_unmeasured_timeout() {
        // Multi-frame startup: first frame sends 129x45, second frame 10ms later settles to 81x27.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(RemoteMsg::Resize { cols: 129, rows: 45 }).unwrap();
        let tx2 = tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let _ = tx2.send(RemoteMsg::Resize { cols: 81, rows: 27 });
        });

        let mut cols = 80;
        let mut rows = 24;
        let mut pending = Vec::new();
        assert_eq!(
            wait_initial_resize(&mut rx, &mut cols, &mut rows, &mut pending, 200).await,
            InitialResize::Ready { measured: true }
        );
        assert_eq!((cols, rows), (81, 27));

        // No layout measurement before timeout -> reports measured: false so reattach won't clobber PTY size.
        let (_tx_idle, mut rx_idle) = tokio::sync::mpsc::unbounded_channel();
        let mut cols = 80;
        let mut rows = 24;
        assert_eq!(
            wait_initial_resize(&mut rx_idle, &mut cols, &mut rows, &mut pending, 20).await,
            InitialResize::Ready { measured: false }
        );
        assert_eq!((cols, rows), (80, 24));
    }

    #[test]
    fn parse_replay_plan_handles_new_metadata_and_legacy_replies() {
        let legacy = serde_json::json!({ "ok": true, "reattached": true });
        assert_eq!(parse_replay_plan(&legacy), None);

        let empty = serde_json::json!({ "ok": true, "replay_bytes": 0, "replay_cols": 129, "replay_rows": 45 });
        assert_eq!(parse_replay_plan(&empty), None);

        let reply = serde_json::json!({
            "ok": true,
            "replay_bytes": 400,
            "replay_cols": 129,
            "replay_rows": 45,
            "replay_resizes": [[300, 81, 27], [120, 100, 30]]
        });
        assert_eq!(
            parse_replay_plan(&reply),
            Some(ReplayPlan {
                total_bytes: 400,
                initial_size: (129, 45),
                resizes: vec![(120, 100, 30), (300, 81, 27)],
            })
        );
    }

    #[test]
    fn apply_replay_prevents_zsh_prompt_sp_and_inline_tui_corruption_across_width_change() {
        use alacritty_terminal::sync::FairMutex;

        // Live pane is 81x27, while the persisted scrollback was emitted at 129x45.
        let live_size = TermSize { columns: 81, lines: 27, cell_width: px(7.5), cell_height: px(17.) };
        let term = FairMutex::new(Term::new(term::Config::default(), &live_size, VoidListener));
        let mut parser: Processor = Processor::new();

        // Reproduce zsh PROMPT_SP (inverse `%` + 128 spaces + `\r\x1b[J`) followed by an
        // inline TUI (like `agy`) drawing a 129-col box and erasing it via cursor-up (`\x1b[2A\r\x1b[J`).
        let mut replay = Vec::new();
        replay.extend_from_slice(b"\x1b[1m\x1b[7m%\x1b[27m\x1b[1m\x1b[0m");
        replay.extend(std::iter::repeat_n(b' ', 128));
        replay.extend_from_slice(b"\r\x1b[J# prompt\r\n");
        let rule_129: String = std::iter::repeat_n('─', 129).collect();
        replay.extend_from_slice(format!("{rule_129}\r\n> OLD_GHOST\r\n{rule_129}").as_bytes());
        replay.extend_from_slice(b"\x1b[2A\r\x1b[JNEW_CLEAN_FRAME");

        apply_replay(
            &mut parser,
            &term,
            &replay,
            (129, 45),
            &[],
            px(7.5),
            px(17.),
        );

        let t = term.lock();
        assert_eq!(t.columns(), 81);
        assert_eq!(t.screen_lines(), 27);
        let mut screen = String::new();
        for indexed in t.renderable_content().display_iter {
            if indexed.point.column.0 == 0 {
                screen.push('\n');
            }
            screen.push(indexed.cell.c);
        }
        assert!(!screen.contains('%'), "zsh PROMPT_SP `%` leaked onto screen:\n{screen}");
        assert!(!screen.contains("OLD_GHOST"), "inline TUI ghost frame leaked:\n{screen}");
        assert!(screen.contains("NEW_CLEAN_FRAME"), "final TUI frame missing:\n{screen}");
    }

    #[test]
    fn encodes_sgr_x10_and_utf8_mouse_reports() {
        let none = Modifiers::default();
        let ctrl = Modifiers::control();

        let sgr = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(
            encode_mouse_report(sgr, 0, 0, 0, true, &none),
            Some(b"\x1b[<0;1;1M".to_vec())
        );
        assert_eq!(
            encode_mouse_report(sgr, 0, 0, 0, false, &none),
            Some(b"\x1b[<0;1;1m".to_vec())
        );
        assert_eq!(
            encode_mouse_report(sgr, 64, 299, 49, true, &none),
            Some(b"\x1b[<64;300;50M".to_vec())
        );
        assert_eq!(
            encode_mouse_report(sgr, 65, 9, 4, true, &ctrl),
            Some(b"\x1b[<81;10;5M".to_vec())
        );

        let x10 = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(
            encode_mouse_report(x10, 0, 0, 0, true, &none),
            Some(vec![0x1b, b'[', b'M', 32, 33, 33])
        );
        assert_eq!(
            encode_mouse_report(x10, 0, 0, 0, false, &none),
            Some(vec![0x1b, b'[', b'M', 35, 33, 33])
        );
        assert_eq!(
            encode_mouse_report(x10, 64, 0, 0, true, &none),
            Some(vec![0x1b, b'[', b'M', 96, 33, 33])
        );
        assert_eq!(encode_mouse_report(x10, 0, 223, 0, true, &none), None);

        let utf8 = TermMode::MOUSE_REPORT_CLICK | TermMode::UTF8_MOUSE;
        let report = encode_mouse_report(utf8, 64, 100, 10, true, &none).unwrap();
        assert!(report.starts_with(b"\x1b[M"));
        assert_eq!(encode_mouse_report(utf8, 64, 2015, 0, true, &none), None);
    }

    #[test]
    fn resolves_scroll_for_tui_agents_pagers_and_primary_scrollback() {
        let none = Modifiers::default();
        let shift = Modifiers::shift();

        // Fullscreen TUI agent (Codex, Claude Code fullscreen, OpenCode, Gemini CLI)
        // in alt screen + SGR mouse mode must receive SGR wheel events, NOT arrows.
        let agent_mode = TermMode::ALT_SCREEN
            | TermMode::ALTERNATE_SCROLL
            | TermMode::MOUSE_DRAG
            | TermMode::SGR_MOUSE;
        assert_eq!(
            resolve_scroll_action(agent_mode, 2, 0, (10, 5), &none),
            ScrollAction::Write(b"\x1b[<64;11;6M\x1b[<64;11;6M".to_vec())
        );
        assert_eq!(
            resolve_scroll_action(agent_mode, -1, 0, (10, 5), &none),
            ScrollAction::Write(b"\x1b[<65;11;6M".to_vec())
        );
        assert_eq!(
            resolve_scroll_action(agent_mode, 0, 1, (10, 5), &none),
            ScrollAction::Write(b"\x1b[<66;11;6M".to_vec())
        );
        assert_eq!(
            resolve_scroll_action(agent_mode, 0, -1, (10, 5), &none),
            ScrollAction::Write(b"\x1b[<67;11;6M".to_vec())
        );
        // Holding Shift in alt-screen mouse mode bypasses mouse reporting without
        // falling back to Up/Down arrows.
        assert_eq!(
            resolve_scroll_action(agent_mode, 1, 0, (10, 5), &shift),
            ScrollAction::None
        );

        // Inline TUI with mouse reporting in primary screen: Shift+scroll scrolls
        // the terminal's own scrollback buffer.
        let inline_mouse = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(
            resolve_scroll_action(inline_mouse, 1, 0, (3, 2), &none),
            ScrollAction::Write(b"\x1b[<64;4;3M".to_vec())
        );
        assert_eq!(
            resolve_scroll_action(inline_mouse, 3, 0, (3, 2), &shift),
            ScrollAction::DisplayDelta(3)
        );

        // Pager like `less` (alt screen + alternate scroll, no mouse mode) gets arrows,
        // respecting APP_CURSOR.
        let pager = TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL;
        assert_eq!(
            resolve_scroll_action(pager, 2, 0, (0, 0), &none),
            ScrollAction::Write(b"\x1b[A\x1b[A".to_vec())
        );
        assert_eq!(
            resolve_scroll_action(pager | TermMode::APP_CURSOR, -1, 0, (0, 0), &none),
            ScrollAction::Write(b"\x1bOB".to_vec())
        );

        // Alt-screen app that explicitly disabled alternate scroll (`?1007l`) and did
        // not request mouse mode must not receive synthesized arrow keys.
        assert_eq!(
            resolve_scroll_action(TermMode::ALT_SCREEN, 1, 0, (0, 0), &none),
            ScrollAction::None
        );

        // Plain shell / inline agent without mouse mode scrolls terminal scrollback.
        assert_eq!(
            resolve_scroll_action(TermMode::default(), 4, 0, (0, 0), &none),
            ScrollAction::DisplayDelta(4)
        );
    }

    #[test]
    fn parsed_tui_escape_sequences_switch_scroll_behavior_end_to_end() {
        let size = TermSize { columns: 80, lines: 24, cell_width: px(8.), cell_height: px(16.) };
        let mut term = Term::new(term::Config::default(), &size, VoidListener);
        let mut parser: Processor = Processor::new();
        let none = Modifiers::default();

        // Enter fullscreen TUI agent mode (alt screen + SGR mouse capture).
        parser.advance(&mut term, b"\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        assert_eq!(
            resolve_scroll_action(*term.mode(), 1, 0, (4, 8), &none),
            ScrollAction::Write(b"\x1b[<64;5;9M".to_vec())
        );

        // Exit TUI agent back to shell prompt.
        parser.advance(&mut term, b"\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[?1049l");
        assert_eq!(
            resolve_scroll_action(*term.mode(), 3, 0, (4, 8), &none),
            ScrollAction::DisplayDelta(3)
        );
    }

    #[test]
    fn accumulates_fractional_trackpad_scroll_and_resets_on_direction_flip() {
        let mut rem = 0.0;
        assert_eq!(accumulate_scroll_steps(&mut rem, 0.35), 0);
        assert_eq!(accumulate_scroll_steps(&mut rem, 0.35), 0);
        assert_eq!(accumulate_scroll_steps(&mut rem, 0.35), 1);
        assert!((rem - 0.05).abs() < 1e-5);

        // Flipping scroll direction clears stale opposite-sign remainder immediately.
        assert_eq!(accumulate_scroll_steps(&mut rem, -1.2), -1);
        assert!((rem + 0.2).abs() < 1e-5);
    }

    #[test]
    fn detects_plain_and_scheme_less_urls_with_clean_punctuation_trimming() {
        let line = "→ FastClaw dev: http://localhost:18955  (ctrl+c to stop)";
        let idx = line.find("localhost").unwrap();
        let (_, _, url) = find_url_at_byte(line, idx).unwrap();
        assert_eq!(url, "http://localhost:18955");
        assert!(find_url_at_byte(line, 0).is_none());

        let parens = "Preview at (http://127.0.0.1:5173/dashboard?tab=1).";
        let idx = parens.find("127.0.0.1").unwrap();
        let (_, _, url) = find_url_at_byte(parens, idx).unwrap();
        assert_eq!(url, "http://127.0.0.1:5173/dashboard?tab=1");

        let wiki = "See https://en.wikipedia.org/wiki/Rust_(programming_language).";
        let idx = wiki.find("Rust_").unwrap();
        let (_, _, url) = find_url_at_byte(wiki, idx).unwrap();
        assert_eq!(url, "https://en.wikipedia.org/wiki/Rust_(programming_language)");

        let ipv6 = "Listening on http://[::1]:3000/api";
        let idx = ipv6.find("::1").unwrap();
        let (_, _, url) = find_url_at_byte(ipv6, idx).unwrap();
        assert_eq!(url, "http://[::1]:3000/api");

        let bare = "Server listening on localhost:18955/app, ready!";
        let idx = bare.find("18955").unwrap();
        let (_, _, url) = find_url_at_byte(bare, idx).unwrap();
        assert_eq!(url, "http://localhost:18955/app");

        let bare_zero = "Bind 0.0.0.0:8000";
        let idx = bare_zero.find("8000").unwrap();
        let (_, _, url) = find_url_at_byte(bare_zero, idx).unwrap();
        assert_eq!(url, "http://0.0.0.0:8000");

        let not_url = "user@localhost:3000 or /tmp/localhost:3000";
        assert!(find_url_at_byte(not_url, not_url.find("3000").unwrap()).is_none());
        assert!(find_url_at_byte(not_url, not_url.rfind("3000").unwrap()).is_none());
    }

    #[test]
    fn detects_wrapped_urls_and_osc8_hyperlinks_in_terminal_grid() {
        let size = TermSize { columns: 30, lines: 10, cell_width: px(8.), cell_height: px(16.) };
        let mut term = Term::new(term::Config::default(), &size, VoidListener);
        let mut parser: Processor = Processor::new();

        // Line wraps inside the URL across row 0 and row 1.
        parser.advance(&mut term, b"dev: http://localhost:18955/very/long/path/page\r\n");
        let m0 = detect_link_in_term(&term, size, GridPoint::new(Line(0), Column(10))).unwrap();
        assert_eq!(m0.url, "http://localhost:18955/very/long/path/page");
        assert_eq!(m0.spans, vec![(0, 5, 30), (1, 0, 17)]);

        let m1 = detect_link_in_term(&term, size, GridPoint::new(Line(1), Column(5))).unwrap();
        assert_eq!(m1, m0);

        // OSC 8 explicit hyperlink on row 2.
        parser.advance(&mut term, b"\x1b]8;;http://localhost:18955\x1b\\Open FastClaw\x1b]8;;\x1b\\\r\n");
        let m2 = detect_link_in_term(&term, size, GridPoint::new(Line(2), Column(3))).unwrap();
        assert_eq!(m2.url, "http://localhost:18955");
        assert_eq!(m2.spans, vec![(2, 0, 13)]);
    }
}
