//! Settings → Workspaces: the workspaces of each device, to make, rename and
//! delete. Every workspace of a device online shows here by itself.

use super::*;
use crate::threads::Workspace;
use crate::workspace_switcher::{EMOJIS, avatar};

/// The workspace being made (`id` None) or changed, with its inputs.
pub(super) struct WorkspaceEditor {
    id: Option<String>,
    icon: Option<String>,
    name: Entity<InputState>,
}

impl Settings {
    fn open_workspace_editor(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.agent_panel.upgrade() else { return };
        let all = panel.read(cx).workspaces();
        let existing = id.as_ref().and_then(|id| all.iter().find(|w| &w.id == id));
        let (title, icon) = match existing {
            Some(w) => (w.title.clone(), w.icon.clone()),
            None => (String::new(), Some(EMOJIS[all.len() % EMOJIS.len()].to_string())),
        };
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(t("Workspace name")));
        name.update(cx, |input, cx| {
            input.set_value(title, window, cx);
            input.focus(window, cx);
        });
        // Enter saves; the dialog would otherwise take it as "OK" and close.
        let sub = cx.subscribe_in(&name, window, |this, _, event: &InputEvent, _, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.save_workspace(cx);
            }
        });
        self._input_subscriptions.push(sub);
        self.workspace_editor = Some(WorkspaceEditor { id, icon, name });
        self.workspace_delete = None;
        cx.notify();
    }

    fn save_workspace(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.workspace_editor else { return };
        let title = editor.name.read(cx).value().trim().to_string();
        if title.is_empty() {
            return;
        }
        let Some(panel) = self.agent_panel.upgrade() else { return };
        let (id, icon) = (editor.id.clone(), editor.icon.clone());
        let device = self.workspace_device.clone();
        panel.update(cx, |panel, cx| match id {
            Some(id) => panel.edit_workspace(&id, title, icon, cx),
            None => {
                let device = device.map(|id| {
                    let name = panel.machine_name(&id, None);
                    (id, name)
                });
                panel.create_workspace(title, icon, device, cx);
            }
        });
        self.workspace_editor = None;
        cx.notify();
    }

    pub(super) fn render_workspaces(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(panel) = self.agent_panel.upgrade() else { return div().into_any_element() };
        let device = self.workspace_device.clone();
        let (all, workspaces, shown, online, device_name) = {
            let panel = panel.read(cx);
            let all = panel.workspaces();
            // As the workspace menu lists them: by the device they are on.
            let workspaces: Vec<Workspace> = all.iter().filter(|w| w.device == device).cloned().collect();
            let online = device.as_deref().is_none_or(|id| panel.machine_online(id));
            let name = device.as_deref().map(|id| {
                let known = all.iter().find(|w| w.device.as_deref() == Some(id)).and_then(|w| w.device_name.clone());
                panel.machine_name(id, known.as_deref())
            });
            (all, workspaces, panel.workspace_id(), online, name)
        };

        let creating = self.workspace_editor.as_ref().is_some_and(|editor| editor.id.is_none());
        // Named as its workspaces know it: an offline device may be known no other way.
        let description = div().text_size(TEXT).text_color(theme.muted_foreground).child(match &device_name {
            None => t("Manage the workspaces on this device.").to_owned(),
            Some(name) => tf("Manage the workspaces on {device}.", &[("device", name.clone())]),
        });
        let toolbar = div()
            .py_3()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(tf("{n} workspaces set up", &[("n", workspaces.len().to_string())])),
            )
            .child(
                Button::new("workspace-add")
                    .outline()
                    .app_icon(IconName::Plus)
                    .app_label(t("New workspace"))
                    // One on another device is made there: it has to answer.
                    .disabled(self.workspace_editor.is_some() || !online)
                    .on_click(cx.listener(|this, _, window, cx| this.open_workspace_editor(None, window, cx))),
            );
        let mut section = div()
            .child(self.device_heading("Workspaces", DeviceFilter::Workspaces, cx))
            .child(description)
            .child(toolbar);
        if let Some(error) = self.workspace_error.clone() {
            section = section.child(Self::error_banner(error, cx));
        }
        if creating {
            section = section.child(Self::card(div().py_3().child(self.render_workspace_editor(cx)), cx));
        }

        let mut rows = div();
        for (ix, w) in workspaces.iter().enumerate() {
            let id = w.id.clone();
            let deletable = Workspace::deletable(&all, &id);
            let w_ssh = w.on_ssh_server();
            let editing = self.workspace_editor.as_ref().is_some_and(|editor| editor.id.as_ref() == Some(&id));
            let threads = panel.read(cx).workspace_thread_count(&id);
            let detail = tf(
                "{projects} projects · {threads} conversations",
                &[("projects", w.projects.len().to_string()), ("threads", threads.to_string())],
            );
            let settings = cx.entity().downgrade();
            let menu = Button::new(("workspace-menu", ix))
                .ghost()
                .app_icon(IconName::Ellipsis)
                .disabled(self.workspace_editor.is_some())
                .dropdown_menu({
                    let id = id.clone();
                    move |menu, _, _| {
                        let edit = {
                            let (settings, id) = (settings.clone(), id.clone());
                            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                                settings.update(cx, |this, cx| this.open_workspace_editor(Some(id.clone()), window, cx)).ok();
                            }
                        };
                        let delete = {
                            let (settings, id) = (settings.clone(), id.clone());
                            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                                settings
                                    .update(cx, |this, cx| {
                                        this.workspace_delete = Some(id.clone());
                                        cx.notify();
                                    })
                                    .ok();
                            }
                        };
                        let can_edit = online || w_ssh;
                        let can_delete = deletable && (online || w_ssh);
                        menu.item(style::menu_item_with_icon(t("Edit"), IconName::Pencil).disabled(!can_edit).on_click(edit))
                            .separator()
                            .item(style::menu_item_with_icon(t("Delete"), IconName::Trash).disabled(!can_delete).on_click(delete))
                    }
                });
            let mut row = div()
                .py_3()
                .flex()
                .flex_col()
                .gap_2()
                .border_b_1()
                .border_color(theme.border.opacity(0.6))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(avatar(w.icon.as_deref(), &w.title, px(24.), cx))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .text_size(TEXT)
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .font_weight(FontWeight::MEDIUM)
                                                .overflow_hidden()
                                                .text_ellipsis()
                                                .whitespace_nowrap()
                                                .child(w.title.clone()),
                                        )
                                        .when(shown.as_ref() == Some(&id), |this| {
                                            this.child(
                                                div()
                                                    .px(px(6.))
                                                    .flex_none()
                                                    .rounded_md()
                                                    .bg(theme.primary.opacity(0.1))
                                                    .text_color(theme.primary)
                                                    .child(t("This window")),
                                            )
                                        }),
                                )
                                .child(div().text_color(theme.muted_foreground).child(detail)),
                        )
                        .child(menu),
                );
            if self.workspace_delete.as_deref() == Some(id.as_str()) {
                // One on another device is deleted there, as it would be here.
                let question = if w.on_ssh_server() {
                    tf(
                        "Delete {name}? Its conversations are deleted from this machine. Nothing on the server is touched.",
                        &[("name", w.title.clone())],
                    )
                } else {
                    tf("Delete {name}? Its projects and conversations move to the first workspace.", &[("name", w.title.clone())])
                };
                let confirm = t("Delete");
                row = row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().text_size(TEXT).child(question))
                        .child(Button::new(("workspace-delete-cancel", ix)).ghost().app_label(t("Cancel")).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.workspace_delete = None;
                                cx.notify();
                            }),
                        ))
                        .child(Button::new(("workspace-delete-confirm", ix)).danger().app_label(confirm).on_click(cx.listener({
                            let id = id.clone();
                            move |this, _, _, cx| {
                                this.workspace_delete = None;
                                this.workspace_error = None;
                                if let Some(panel) = this.agent_panel.upgrade() {
                                    let delete = panel.update(cx, |panel, cx| panel.delete_workspace(&id, cx));
                                    cx.spawn(async move |this, cx| {
                                        if let Err(err) = delete.await {
                                            this.update(cx, |this, cx| {
                                                this.workspace_error = Some(err);
                                                cx.notify();
                                            })
                                            .ok();
                                        }
                                    })
                                    .detach();
                                }
                                cx.notify();
                            }
                        }))),
                );
            }
            if editing {
                row = row.child(self.render_workspace_editor(cx));
            }
            rows = rows.child(row);
        }
        if workspaces.is_empty() {
            section = section.child(
                div().py_4().text_size(TEXT).text_color(theme.muted_foreground).child(t("No workspaces here yet.")),
            );
        } else {
            section = section.child(Self::card(rows, cx));
        }

        section.into_any_element()
    }

    fn render_workspace_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(editor) = &self.workspace_editor else { return div().into_any_element() };
        let title = editor.name.read(cx).value().to_string();
        let icon = editor.icon.clone();
        let mut grid = div().flex().flex_wrap().gap(px(2.));
        for (ix, emoji) in EMOJIS.iter().enumerate() {
            let selected = icon.as_deref() == Some(*emoji);
            grid = grid.child(
                div()
                    .id(("workspace-emoji", ix))
                    .size(px(30.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .cursor_pointer()
                    .text_size(px(18.))
                    .when(selected, |this| this.bg(theme.list_active))
                    .hover(|this| this.bg(theme.list_hover))
                    .child(emoji.to_string())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(editor) = &mut this.workspace_editor {
                            editor.icon = Some(emoji.to_string());
                        }
                        cx.notify();
                    })),
            );
        }
        let creating = editor.id.is_none();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(avatar(icon.as_deref(), &title, px(28.), cx))
                    .child(div().flex_1().child(Input::new(&editor.name).text_size(TEXT))),
            )
            .child(grid)
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .child(Button::new("workspace-editor-cancel").ghost().app_label(t("Cancel")).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.workspace_editor = None;
                            cx.notify();
                        },
                    )))
                    .child(
                        Button::new("workspace-editor-save")
                            .primary()
                            .app_label(if creating { t("Create") } else { t("Save") })
                            .on_click(cx.listener(|this, _, _, cx| this.save_workspace(cx))),
                    ),
            )
            .into_any_element()
    }
}
