//! Terminal: a shell in the project directory, on the workspace's device.

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::*;

use super::{Extension, Host, Manifest, Request, Surface, SurfaceContext, SurfaceView, empty_state};
use crate::i18n::tf;
use crate::terminal::{TerminalOpenUrl, TerminalView};

pub struct TerminalExt {
    manifest: Manifest,
}

impl Default for TerminalExt {
    fn default() -> Self {
        Self {
            manifest: Manifest {
                id: "terminal",
                name: "Terminal",
                icon: IconName::SquareTerminal,
                key: 'T',
            },
        }
    }
}

impl Extension for TerminalExt {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn multiple(&self) -> bool {
        true
    }

    fn build(&self, ctx: &SurfaceContext, host: Host, window: &mut Window, cx: &mut App) -> Box<dyn Surface> {
        Box::new(cx.new(|cx| {
            TerminalSurface::new(ctx.machine.clone(), ctx.project.clone(), ctx.bot.clone(), ctx.thread, Some(host), window, cx)
        }))
    }
}

pub struct TerminalSurface {
    /// The device the shell runs on; `None` is this one.
    machine: Option<String>,
    cwd: Option<PathBuf>,
    bot: Option<String>,
    thread: Option<u64>,
    terminal: Result<Entity<TerminalView>, String>,
    host: Option<Host>,
    _link_sub: Option<Subscription>,
    /// It runs a command (an agent's CLI): it stays as it is when the
    /// workspace moves to another project.
    pinned: bool,
}

impl TerminalSurface {
    pub(crate) fn from_session(terminal: Entity<TerminalView>) -> Self {
        Self {
            machine: None,
            cwd: None,
            bot: None,
            thread: None,
            terminal: Ok(terminal),
            host: None,
            _link_sub: None,
            pinned: true,
        }
    }

    pub(crate) fn set_host(&mut self, host: Host, window: &mut Window, cx: &mut Context<Self>) {
        self.host = Some(host);
        self._link_sub = Self::subscribe_links(&self.terminal, self.host.as_ref(), window, cx);
    }

    fn subscribe_links(
        terminal: &Result<Entity<TerminalView>, String>,
        host: Option<&Host>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Subscription> {
        let terminal = terminal.as_ref().ok()?;
        let host = host?.clone();
        Some(cx.subscribe_in(terminal, window, move |_, _, event: &TerminalOpenUrl, window, cx| {
            host.request(
                Request::OpenUrlOn {
                    machine: event.machine.clone(),
                    url: event.url.clone(),
                },
                window,
                cx,
            );
        }))
    }

    /// Open a dedicated pinned terminal on `machine` (`None` = this device),
    /// optionally running `command` immediately while keeping the shell open.
    pub(crate) fn for_command(
        machine: Option<String>,
        command: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Self {
        match machine {
            None => {
                // Run where chats without a project do, not in the project:
                // signing in to an agent has nothing to do with it, and the CLI
                // would otherwise ask to trust the project's folder.
                let chats = crate::paths::home().join("threads");
                let cwd = std::fs::create_dir_all(&chats).ok().map(|_| chats);
                let terminal = TerminalView::new(cwd.clone(), cx)
                    .map_err(|err| tf("Failed to start a shell: {err}", &[("err", format!("{err:#}"))]));
                if let (Ok(terminal), Some(cmd)) = (&terminal, command) {
                    terminal.update(cx, |terminal, _| terminal.run_command(cmd));
                }
                Self { machine: None, cwd, bot: None, thread: None, terminal, host: None, _link_sub: None, pinned: true }
            }
            Some(machine) => {
                let terminal = Ok(TerminalView::remote_interactive(
                    machine.clone(),
                    command.map(str::to_string),
                    cx,
                ));
                Self { machine: Some(machine), cwd: None, bot: None, thread: None, terminal, host: None, _link_sub: None, pinned: true }
            }
        }
    }

    fn new(
        machine: Option<String>,
        cwd: Option<PathBuf>,
        bot: Option<String>,
        thread: Option<u64>,
        host: Option<Host>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let terminal = Self::shell(machine.clone(), cwd.clone(), bot.clone(), thread, cx);
        let link_sub = Self::subscribe_links(&terminal, host.as_ref(), window, cx);
        Self { machine, cwd, bot, thread, terminal, host, _link_sub: link_sub, pinned: false }
    }

    fn session_id(machine: Option<&str>, cwd: Option<&PathBuf>, bot: Option<&str>) -> String {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        machine.hash(&mut h);
        cwd.map(|p| p.to_string_lossy().into_owned()).hash(&mut h);
        bot.hash(&mut h);
        format!("surface-{:016x}", h.finish())
    }

    fn shell(
        machine: Option<String>,
        cwd: Option<PathBuf>,
        bot: Option<String>,
        thread: Option<u64>,
        cx: &mut Context<Self>,
    ) -> Result<Entity<TerminalView>, String> {
        match machine {
            None => {
                let cwd = cwd.or_else(|| {
                    let bot = bot.as_deref()?;
                    let dir = crate::paths::bot_dir(bot).join("workspace");
                    let _ = std::fs::create_dir_all(&dir);
                    dir.exists().then_some(dir)
                });
                let sid = Self::session_id(None, cwd.as_ref(), bot.as_deref());
                TerminalView::mux(None, sid, cwd, false, cx)
                    .map_err(|err| tf("Failed to start a shell: {err}", &[("err", format!("{err:#}"))]))
            }
            // The workspace is on another device: attach to a persistent headless
            // mux session there when no bot/thread dir lookup is needed (SSH servers
            // tunnel `/pty` through `codeany serve` and fall back to `ssh -t` if older).
            Some(machine) => {
                if bot.is_none() && thread.is_none() {
                    let sid = Self::session_id(Some(&machine), cwd.as_ref(), None);
                    if let Ok(view) = TerminalView::mux(Some(machine.clone()), sid, cwd.clone(), false, cx) {
                        return Ok(view);
                    }
                }
                Ok(TerminalView::remote(machine, cwd, bot, thread, cx))
            }
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Ok(terminal) = &self.terminal {
            terminal.read(cx).focus_handle(cx).focus(window, cx);
        }
    }
}

/// A tab's name for a command line: the program it starts, e.g. `gemini`.
pub(crate) fn command_title(command: &str) -> String {
    // `shell_command` quotes the program last, after any variables' values.
    let program = command
        .split('\'')
        .skip(1)
        .step_by(2)
        .last()
        .unwrap_or(command)
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command);
    let program = program.strip_suffix(".exe").or_else(|| program.strip_suffix(".cmd")).unwrap_or(program);
    if program.is_empty() { command.to_string() } else { program.to_string() }
}

impl SurfaceView for TerminalSurface {
    fn set_context(&mut self, ctx: &SurfaceContext, window: &mut Window, cx: &mut Context<Self>) {
        // A new project, bot, plain chat thread, or device gets a fresh shell in its directory.
        if !self.pinned
            && (ctx.project != self.cwd || ctx.machine != self.machine || ctx.bot != self.bot || ctx.thread != self.thread)
        {
            let focused = self.terminal.as_ref().is_ok_and(|terminal| terminal.read(cx).focus_handle(cx).is_focused(window));
            *self = Self::new(ctx.machine.clone(), ctx.project.clone(), ctx.bot.clone(), ctx.thread, self.host.clone(), window, cx);
            if focused {
                self.focus(window, cx);
            }
            cx.notify();
        }
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active {
            self.focus(window, cx);
        }
    }
}

impl Render for TerminalSurface {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.terminal {
            Ok(terminal) => div().size_full().child(terminal.clone()).into_any_element(),
            Err(err) => empty_state(err.clone(), cx).into_any_element(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::command_title;

    #[test]
    fn names_a_tab_after_its_program() {
        assert_eq!(command_title("'/Users/u/.local/bin/gemini'"), "gemini");
        assert_eq!(command_title("API_KEY='x' '/opt/bin/hermes' login"), "hermes");
        assert_eq!(command_title(r"& 'C:\Users\u\AppData\Roaming\npm\codex.cmd' login"), "codex");
    }
}
