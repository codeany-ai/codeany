//! The agent panel's conversation and thread list as views of their own.
//!
//! The workspace embeds them cached: a frame redraws one of them only when
//! the panel changed. Without that, any animation in the window (the
//! spinner on a running tab, a pulsing status dot, "Working…") would
//! rebuild the whole workspace every frame while an agent works.

use gpui_kit::*;

use crate::{agent_panel::AgentPanel, terminal_workspace::TerminalWorkspace};

pub struct ChatView {
    panel: Entity<AgentPanel>,
    _observe: [Subscription; 2],
}

impl ChatView {
    pub fn new(panel: Entity<AgentPanel>, cx: &mut Context<Self>) -> Self {
        let _observe = [
            cx.observe(&panel, |_, _, cx| cx.notify()),
            // Text sizes change row heights too.
            cx.observe_global::<crate::style::ThemeEpoch>(|this: &mut Self, cx| {
                this.panel.read(cx).remeasure_chat();
                cx.notify();
            }),
        ];
        Self { panel, _observe }
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.panel.update(cx, |panel, cx| panel.render_chat(window, cx))
    }
}

pub struct SidebarView {
    panel: Entity<AgentPanel>,
    terminal_workspace: Entity<TerminalWorkspace>,
    _observe: [Subscription; 3],
}

impl SidebarView {
    pub fn new(
        panel: Entity<AgentPanel>,
        terminal_workspace: Entity<TerminalWorkspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let _observe = [
            cx.observe(&panel, |_, _, cx| cx.notify()),
            cx.observe(&terminal_workspace, |_, _, cx| cx.notify()),
            cx.observe_global::<crate::style::ThemeEpoch>(|_, cx| cx.notify()),
        ];
        Self {
            panel,
            terminal_workspace,
            _observe,
        }
    }
}

impl Render for SidebarView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tw = self.terminal_workspace.clone();
        self.panel.update(cx, |panel, cx| panel.render_sidebar(Some(&tw), cx))
    }
}

/// The chat composer as a view of its own so keystrokes that update composer
/// chrome (send button state, bot pill expansion, group `@mention` menu) only
/// redraw the composer instead of the transcript, sidebar, and workspace.
pub struct ComposerView {
    panel: WeakEntity<AgentPanel>,
    _observe: [Subscription; 2],
}

impl ComposerView {
    pub fn new(panel: &Entity<AgentPanel>, cx: &mut Context<Self>) -> Self {
        let _observe = [
            cx.observe(panel, |_, _, cx| cx.notify()),
            cx.observe_global::<crate::style::ThemeEpoch>(|_, cx| cx.notify()),
        ];
        Self {
            panel: panel.downgrade(),
            _observe,
        }
    }
}

impl Render for ComposerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(panel) = self.panel.upgrade() else {
            return div().into_any_element();
        };
        panel.update(cx, |panel, cx| panel.render_active_composer(window, cx))
    }
}

/// A view embedded so it redraws only when it changed.
pub fn cached(view: impl Into<AnyView>) -> impl IntoElement {
    view.into().cached(StyleRefinement::default().size_full())
}
