//! The workspace menu at the top of the sidebar, as Termany has it: the
//! workspaces that can be opened now (one on another device carries its
//! name), then New workspace, Import from another device, and Manage
//! workspaces, which opens Settings → Workspaces to change or remove them.
//! Creating and importing happen inside the menu.

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::i18n::{t, tf};
use crate::style::AppButtonStyle as _;
use crate::style::layout;
use crate::style::size::{ICON, TEXT};
use crate::threads::Workspace;

/// Icons to pick from, like Termany's picker (a short list).
pub(crate) const EMOJIS: &[&str] = &[
    "⭐", "🔥", "🚀", "💻", "🖥️", "🏠", "🏢", "🧪", "🛠️", "📦", "📚", "🎨", "🌱", "🌊", "⚡", "🍀", "🐱", "🐦", "🦊",
    "🐼", "🍎", "☕", "🎯", "🧠",
];

/// Id prefix of the one workspace an older CodeAny (without workspaces)
/// offers: all of that device's conversations.
pub(crate) use crate::threads::LEGACY_WORKSPACE as LEGACY;

pub enum WorkspaceMenuEvent {
    Activate(String),
    /// Show the workspace in a window of its own.
    OpenInNewWindow(String),
    Create { title: String, icon: Option<String>, device: Option<(String, String)> },
    /// Open Settings → Workspaces, where they are made, changed and removed.
    ManageWorkspaces,
}

/// Another device that can hold or share workspaces.
#[derive(Clone)]
pub struct MenuDevice {
    pub id: String,
    pub name: String,
    pub online: bool,
}

enum Mode {
    List,
    /// A new workspace (changing one is in Settings → Workspaces).
    Form { icon: Option<String>, device: Option<String> },
}

pub struct WorkspaceMenu {
    workspaces: Vec<Workspace>,
    active: Option<String>,
    /// The workspaces other windows show.
    elsewhere: Vec<String>,
    devices: Vec<MenuDevice>,
    mode: Mode,
    name: Entity<InputState>,
    _subscription: Subscription,
    _load: Option<Task<()>>,
}

impl EventEmitter<WorkspaceMenuEvent> for WorkspaceMenu {}

/// A workspace's icon: its emoji, else the title's initial on a tile.
pub fn avatar(icon: Option<&str>, title: &str, size: Pixels, cx: &App) -> AnyElement {
    let theme = cx.theme();
    match icon.filter(|i| !i.is_empty()) {
        Some(emoji) => div()
            .size(size)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .text_size(size * 0.78)
            .child(emoji.to_string())
            .into_any_element(),
        None => div()
            .size(size)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(size * 0.25)
            .bg(theme.secondary)
            .text_size(size * 0.55)
            .font_weight(FontWeight::SEMIBOLD)
            .child(title.trim().chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into()))
            .into_any_element(),
    }
}

impl WorkspaceMenu {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(t("Workspace name")));
        let _subscription = cx.subscribe(&name, |this: &mut Self, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.submit(cx);
            }
        });
        Self {
            workspaces: Vec::new(),
            active: None,
            elsewhere: Vec::new(),
            devices: Vec::new(),
            mode: Mode::List,
            name,
            _subscription,
            _load: None,
        }
    }

    /// What to show as the menu opens.
    /// `elsewhere`: the workspaces other windows show.
    pub fn open(
        &mut self,
        workspaces: Vec<Workspace>,
        active: Option<String>,
        elsewhere: Vec<String>,
        devices: Vec<MenuDevice>,
        cx: &mut Context<Self>,
    ) {
        self.workspaces = workspaces;
        self.active = active;
        self.elsewhere = elsewhere;
        self.devices = devices;
        self.mode = Mode::List;
        cx.notify();
    }

    fn start_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let icon = Some(EMOJIS[self.workspaces.len() % EMOJIS.len()].to_string());
        self.mode = Mode::Form { icon, device: None };
        self.name.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let Mode::Form { icon, device } = &self.mode else { return };
        let title = self.name.read(cx).value().trim().to_string();
        if title.is_empty() {
            return;
        }
        let event = WorkspaceMenuEvent::Create {
            title,
            icon: icon.clone(),
            device: device
                .as_ref()
                .and_then(|d| self.devices.iter().find(|m| &m.id == d))
                .map(|d| (d.id.clone(), d.name.clone())),
        };
        self.mode = Mode::List;
        cx.emit(event);
    }

    fn render_list(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let mut list = div().flex().flex_col().gap(px(2.));
        // Only what can be opened now: this machine's, and those of devices
        // online (the one shown stays, so the menu always says where it is).
        let reachable = |w: &&Workspace| {
            self.active.as_ref() == Some(&w.id)
                || w.device.as_ref().is_none_or(|id| {
                    crate::ssh::is_ssh(id) || self.devices.iter().any(|d| &d.id == id && d.online)
                })
        };
        for (ix, w) in self.workspaces.iter().filter(reachable).enumerate() {
            let active = self.active.as_ref() == Some(&w.id);
            let elsewhere = self.elsewhere.contains(&w.id);
            let device = w.device.as_ref().map(|id| {
                let found = self.devices.iter().find(|d| &d.id == id);
                let name = found.map(|d| d.name.clone()).or(w.device_name.clone()).unwrap_or_else(|| id.clone());
                (name, found.is_some_and(|d| d.online))
            });
            let (pick, detach) = (w.id.clone(), w.id.clone());
            list = list.child(
                div()
                    .id(("workspace", ix))
                    .group("workspace-row")
                    .h(px(36.))
                    .px(layout::SPACE_2)
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .rounded(layout::RADIUS)
                    .cursor_pointer()
                    .text_size(TEXT)
                    .hover(|this| this.bg(theme.list_hover))
                    .child(avatar(w.icon.as_deref(), &w.title, px(18.), cx))
                    .child(div().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(w.title.clone()))
                    .when_some(device, |this, (name, online)| {
                        this.child(
                            div()
                                .flex_none()
                                .px(px(6.))
                                .rounded(px(4.))
                                .bg(theme.secondary)
                                .text_size(TEXT * 0.85)
                                .text_color(theme.muted_foreground)
                                .child(name),
                        )
                        .when(!online, |this| {
                            this.child(div().flex_none().text_size(TEXT * 0.85).text_color(theme.muted_foreground).child(t("offline")))
                        })
                    })
                    .child(div().flex_1())
                    // One slot at the end, the same for every row: the one
                    // shown has a check, one shown in another window says
                    // so, and any other offers a window of its own on hover.
                    .child(
                        div()
                            .flex_none()
                            .size(ICON)
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(active, |this| this.child(Icon::new(IconName::Check).size(ICON).text_color(theme.primary)))
                            .when(elsewhere, |this| this.child(Icon::new(IconName::ExternalLink).size(ICON).text_color(theme.muted_foreground)))
                            .when(!active && !elsewhere, |this| {
                                this.child(
                                    div()
                                        .id(("window-workspace", ix))
                                        .invisible()
                                        .group_hover("workspace-row", |this| this.visible())
                                        .cursor_pointer()
                                        .text_color(theme.muted_foreground)
                                        .hover(|this| this.text_color(theme.foreground))
                                        .child(Icon::new(IconName::ExternalLink).size(ICON))
                                        .tooltip(|window, cx| gpui_kit::component::tooltip::Tooltip::new(t("Open in New Window")).build(window, cx))
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.stop_propagation();
                                            cx.emit(WorkspaceMenuEvent::OpenInNewWindow(detach.clone()));
                                        })),
                                )
                            }),
                    )
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(WorkspaceMenuEvent::Activate(pick.clone())))),
            );
        }
        let action = |id: &'static str, icon: IconName, label: SharedString| {
            div()
                .id(id)
                .h(px(34.))
                .px(layout::SPACE_2)
                .flex()
                .items_center()
                .gap(layout::SPACE_2)
                .rounded(layout::RADIUS)
                .cursor_pointer()
                .text_size(TEXT)
                .hover(|this| this.bg(theme.list_hover))
                .child(div().size(px(20.)).flex().items_center().justify_center().child(Icon::new(icon).size(ICON).text_color(theme.muted_foreground)))
                .child(label)
        };
        list.child(div().my_1().h(px(1.)).bg(theme.border))
            .child(
                action("new-workspace", IconName::Plus, t("New workspace").into())
                    .on_click(cx.listener(|this, _, window, cx| this.start_form(window, cx))),
            )
            .child(
                action("manage-workspaces", IconName::Settings, t("Manage workspaces").into())
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(WorkspaceMenuEvent::ManageWorkspaces))),
            )
    }

    fn render_form(&self, icon: Option<&String>, device: Option<&String>, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let title = self.name.read(cx).value().to_string();
        let mut grid = div().flex().flex_wrap().gap(px(2.));
        for (ix, emoji) in EMOJIS.iter().enumerate() {
            let selected = icon.map(String::as_str) == Some(*emoji);
            grid = grid.child(
                div()
                    .id(("emoji", ix))
                    .size(px(30.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(layout::RADIUS)
                    .cursor_pointer()
                    .text_size(px(18.))
                    .when(selected, |this| this.bg(theme.list_active))
                    .hover(|this| this.bg(theme.list_hover))
                    .child(emoji.to_string())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Mode::Form { icon, .. } = &mut this.mode {
                            *icon = Some(emoji.to_string());
                        }
                        cx.notify();
                    })),
            );
        }
        let mut form = div()
            .flex()
            .flex_col()
            .gap(layout::SPACE_2)
            .child(
                div()
                    .text_size(TEXT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t("New workspace")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .child(avatar(icon.map(String::as_str), &title, px(28.), cx))
                    .child(div().flex_1().child(Input::new(&self.name).small().text_size(TEXT))),
            )
            .child(grid);
        // Where a new one lives: this device, or another that is online.
        if self.devices.iter().any(|d| d.online) {
            let row = |id: ElementId, label: String, selected: bool, enabled: bool| {
                div()
                    .id(id)
                    .h(px(30.))
                    .px(layout::SPACE_2)
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .rounded(layout::RADIUS)
                    .text_size(TEXT)
                    .when(enabled, |this| this.cursor_pointer().hover(|this| this.bg(theme.list_hover)))
                    .when(!enabled, |this| this.text_color(theme.muted_foreground))
                    .child(div().flex_1().child(label))
                    .when(selected, |this| this.child(Icon::new(IconName::Check).size(ICON).text_color(theme.primary)))
            };
            form = form
                .child(div().text_size(TEXT).text_color(theme.muted_foreground).child(t("Device")))
                .child(
                    row("device-self".into(), tf("This machine ({name})", &[("name", crate::remote::this_name())]), device.is_none(), true)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Mode::Form { device, .. } = &mut this.mode {
                                *device = None;
                            }
                            cx.notify();
                        })),
                );
            // Only devices online: a workspace is made on its device.
            for (ix, d) in self.devices.iter().filter(|d| d.online).enumerate() {
                let label = d.name.clone();
                let pick = d.id.clone();
                let online = d.online;
                form = form.child(
                    row(("device", ix).into(), label, device == Some(&d.id), online).on_click(cx.listener(move |this, _, _, cx| {
                        if !online {
                            return;
                        }
                        if let Mode::Form { device, .. } = &mut this.mode {
                            *device = Some(pick.clone());
                        }
                        cx.notify();
                    })),
                );
            }
        }
        form.child(
            div()
                .flex()
                .justify_end()
                .gap(layout::SPACE_2)
                .child(
                    Button::new("cancel-workspace-form")
                        .ghost()
                        .small()
                        .app_label(t("Cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.mode = Mode::List;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("submit-workspace-form")
                        .primary()
                        .small()
                        .app_label(t("Create"))
                        .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                ),
        )
    }

}

impl Render for WorkspaceMenu {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.mode {
            Mode::List => self.render_list(cx),
            Mode::Form { icon, device } => {
                let (icon, device) = (icon.clone(), device.clone());
                self.render_form(icon.as_ref(), device.as_ref(), cx)
            }
        };
        div().w(px(300.)).p(layout::SPACE_2).child(body)
    }
}
