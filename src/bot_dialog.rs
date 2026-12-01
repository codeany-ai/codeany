//! Make or edit a bot and start or edit a group chat of bots.

use crate::style::AppButtonStyle as _;

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    menu::DropdownMenu as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::bots::{self, Bot, GROUP_MAX, GROUP_MIN};
use crate::desktop_core::BotProfile;
use crate::i18n::{t, tf};
use crate::style::layout;
use crate::style::size::{ICON, TEXT};

pub const WIDTH: f32 = 520.;

pub enum BotDialogEvent {
    Save(BotProfile),
    Cancel,
}

pub struct BotDialog {
    bot_id: Option<String>,
    avatar: String,
    name: Entity<InputState>,
    description: Entity<InputState>,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<BotDialogEvent> for BotDialog {}

impl BotDialog {
    pub fn new(bot: Option<Bot>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (bot_id, avatar, name, description) = match bot {
            Some(bot) => (Some(bot.id), bot.avatar, bot.name, bot.description),
            None => {
                let avatar = bots::AVATARS[crate::threads::now_secs() as usize % bots::AVATARS.len()];
                (None, avatar.to_string(), String::new(), String::new())
            }
        };
        let mut input = |value: String, placeholder| {
            cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder(t(placeholder));
                input.set_value(value, window, cx);
                input
            })
        };
        let name = input(name, "e.g. Code Reviewer");
        let description = input(description, "What it is for, in one line");
        let _subscriptions = [&name, &description].map(|input| {
            cx.subscribe(input, |this: &mut Self, _, event: &InputEvent, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.submit(cx),
                _ => {}
            })
        });
        Self { bot_id, avatar, name, description, _subscriptions }
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.name.update(cx, |input, cx| input.focus(window, cx));
    }

    fn name(&self, cx: &App) -> String {
        // Mentions supply their own leading @.
        self.name.read(cx).value()
            .trim_end()
            .trim_start_matches(|ch: char| ch == '@' || ch.is_whitespace())
            .chars()
            .take(40)
            .collect()
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let name = self.name(cx);
        if !name.is_empty() {
            cx.emit(BotDialogEvent::Save(BotProfile {
                name,
                avatar: self.avatar.clone(),
                description: self.description.read(cx).value().trim().to_string(),
            }));
        }
    }
}

/// A labelled row of a dialog.
fn field(label: &'static str, hint: Option<&'static str>, content: impl IntoElement, cx: &App) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(layout::SPACE_1)
        .child(div().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(t(label)))
        .child(content)
        .when_some(hint, |this, hint| {
            this.child(div().text_size(TEXT).text_color(cx.theme().muted_foreground).child(t(hint)))
        })
}

impl Render for BotDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let me = cx.entity().downgrade();
        let ready = !self.name(cx).is_empty();

        // Its face, with a mark that it can be changed.
        let face = px(76.);
        let avatar_picker = Button::new("bot-avatar")
            .ghost()
            .h(face + px(4.))
            .w(face + px(4.))
            .p_0()
            .rounded_full()
            .child(
                div()
                    .relative()
                    .child(bots::avatar(&self.avatar, self.bot_id.as_deref().unwrap_or(&self.avatar), face, cx))
                    .child(
                        div()
                            .absolute()
                            .right(px(-2.))
                            .bottom(px(-2.))
                            .size(px(26.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.background)
                            .child(Icon::new(IconName::ChevronDown).size(ICON).text_color(theme.muted_foreground)),
                    ),
            )
            .dropdown_menu({
                let me = me.clone();
                move |menu, _, _| {
                    bots::AVATARS.into_iter().fold(menu, |menu, emoji| {
                        let me = me.clone();
                        menu.item(crate::style::menu_item(emoji).on_click(move |_, _, cx| {
                            me.update(cx, |this, cx| {
                                this.avatar = emoji.to_string();
                                cx.notify();
                            })
                            .ok();
                        }))
                    })
                }
            });

        div()
            .flex()
            .flex_col()
            .gap(layout::SPACE_4)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_4)
                    .child(avatar_picker)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(layout::SPACE_2)
                            .child(field("Name", None, Input::new(&self.name).text_size(TEXT), cx))
                            .child(field("Description", None, Input::new(&self.description).text_size(TEXT), cx)),
                    ),
            )
            .child(
                div()
                    .mt(layout::SPACE_2)
                    .flex()
                    .justify_end()
                    .gap(layout::SPACE_2)
                    .child(
                        Button::new("bot-dialog-cancel")
                            .ghost()
                            .app_label(t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(BotDialogEvent::Cancel))),
                    )
                    .child(
                        Button::new("bot-dialog-submit")
                            .primary()
                            .disabled(!ready)
                            .app_label(t(if self.bot_id.is_some() { "Save" } else { "Create bot" }))
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            )
    }
}

// ---- Group chats -------------------------------------------------------------

pub enum GroupDialogEvent {
    Save(bots::Group),
    /// Make a bot first: there are not enough for a group.
    NewBot,
    Cancel,
}

pub struct GroupDialog {
    /// The group being made or edited, as it was.
    group: bots::Group,
    editing: bool,
    title: Entity<InputState>,
    description: Entity<InputState>,
    rules: Entity<TextareaState>,
    /// Every bot to pick from.
    bots: Vec<Bot>,
    picked: Vec<String>,
    /// The folder its bots share; `None`: the group chat's own.
    folder: Option<PathBuf>,
    _subscription: Subscription,
}

impl EventEmitter<GroupDialogEvent> for GroupDialog {}

impl GroupDialog {
    /// A dialog for a new group, or editing `group`.
    pub fn new(bots: Vec<Bot>, group: Option<bots::Group>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editing = group.is_some();
        let group = group.unwrap_or_else(|| bots::Group::new(String::new(), Vec::new(), None));
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(t("Named after its bots, unless you name it"));
            input.set_value(group.name.clone(), window, cx);
            input
        });
        let description = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(t("What it is for, in one line"));
            input.set_value(group.description.clone(), window, cx);
            input
        });
        let rules = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx)
                .auto_grow(3, 10)
                .placeholder(t("How its bots work together: who leads, who does what, how they answer…"));
            input.set_value(group.rules.clone(), window, cx);
            input
        });
        let (picked, folder) = (group.bots.clone(), group.folder.clone());
        let _subscription = cx.subscribe(&input, |this: &mut Self, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.submit(cx);
            }
        });
        Self { group, editing, title: input, description, rules, bots, picked, folder, _subscription }
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.title.update(cx, |input, cx| input.focus(window, cx));
    }

    fn ready(&self) -> bool {
        (GROUP_MIN..=GROUP_MAX).contains(&self.picked.len())
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if !self.ready() {
            return;
        }
        let typed = self.title.read(cx).value().trim().to_string();
        let title = if typed.is_empty() {
            let names: Vec<&str> = self
                .picked
                .iter()
                .filter_map(|id| self.bots.iter().find(|b| &b.id == id).map(|b| b.name.as_str()))
                .collect();
            names.join(", ")
        } else {
            typed
        };
        let mut group = self.group.clone();
        group.name = title;
        group.description = self.description.read(cx).value().trim().to_string();
        group.rules = self.rules.read(cx).value().trim().to_string();
        group.bots = self.picked.clone();
        group.folder = self.folder.clone();
        cx.emit(GroupDialogEvent::Save(group));
    }

    fn toggle(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(ix) = self.picked.iter().position(|p| p == id) {
            self.picked.remove(ix);
        } else if self.picked.len() < GROUP_MAX {
            self.picked.push(id.to_string());
        }
        cx.notify();
    }
}

impl Render for GroupDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let full = self.picked.len() >= GROUP_MAX;
        let too_few = self.bots.len() < GROUP_MIN;
        let list = div()
            .id("group-bots")
            .max_h(px(320.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(self.bots.iter().map(|bot| {
                let picked = self.picked.contains(&bot.id);
                let id = bot.id.clone();
                div()
                    .id(SharedString::from(format!("group-bot-{}", bot.id)))
                    .h(px(44.))
                    .px(layout::SPACE_2)
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .rounded(layout::RADIUS)
                    .cursor_pointer()
                    .when(picked, |this| this.bg(theme.list_active))
                    .when(!picked && full, |this| this.opacity(0.5).cursor_default())
                    .hover(|this| this.bg(theme.list_hover))
                    .child(bots::avatar(&bot.avatar, &bot.id, px(30.), cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(bot.name.clone()))
                            .when(!bot.description.is_empty(), |this| {
                                this.child(
                                    div()
                                        .text_size(TEXT)
                                        .text_color(theme.muted_foreground)
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .child(bot.description.clone()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .size(px(18.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .border_1()
                            .border_color(if picked { theme.primary } else { theme.border })
                            .when(picked, |this| {
                                this.bg(theme.primary)
                                    .child(Icon::new(IconName::Check).size(px(12.)).text_color(theme.primary_foreground))
                            }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle(&id, cx)))
            }));
        div()
            .flex()
            .flex_col()
            .gap(layout::SPACE_3)
            .child(field("Group name", None, Input::new(&self.title).text_size(TEXT), cx))
            .child(field("Description", None, Input::new(&self.description).text_size(TEXT), cx))
            .child(field(
                "Rules",
                Some("Told to each of its bots at the start of its sessions in the group."),
                div()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.input)
                    .child(Textarea::new(&self.rules).text_size(TEXT).appearance(false).bordered(false)),
                cx,
            ))
            .child(field(
                "Shared folder",
                Some("Every bot in the group works here, so each can use what the others made."),
                folder_row(
                    "group-folder",
                    &self.folder,
                    t("The group chat's own folder"),
                    cx.listener(|_, _, window, cx| choose_folder(window, cx, |this: &mut Self, path| this.folder = path)),
                    cx.listener(|this, _, _, cx| {
                        this.folder = None;
                        cx.notify();
                    }),
                    cx,
                ),
                cx,
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(div().flex_1().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(t("Bots")))
                    .child(
                        div().text_size(TEXT).text_color(theme.muted_foreground).child(tf(
                            "{n} of {min}–{max}",
                            &[
                                ("n", self.picked.len().to_string()),
                                ("min", GROUP_MIN.to_string()),
                                ("max", GROUP_MAX.to_string()),
                            ],
                        )),
                    ),
            )
            .map(|this| {
                if too_few {
                    this.child(
                        div()
                            .py_4()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(layout::SPACE_2)
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(tf("A group chat needs at least {n} bots.", &[("n", GROUP_MIN.to_string())]))
                            .child(
                                Button::new("group-new-bot")
                                    .outline()
                                    .small()
                                    .app_icon(IconName::Plus)
                                    .app_label(t("Create bot"))
                                    .on_click(cx.listener(|_, _, _, cx| cx.emit(GroupDialogEvent::NewBot))),
                            ),
                    )
                } else {
                    this.child(list)
                }
            })
            .child(
                div()
                    .mt(layout::SPACE_2)
                    .flex()
                    .justify_end()
                    .gap(layout::SPACE_2)
                    .child(
                        Button::new("group-dialog-cancel")
                            .ghost()
                            .app_label(t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(GroupDialogEvent::Cancel))),
                    )
                    .child(
                        Button::new("group-dialog-submit")
                            .primary()
                            .disabled(!self.ready())
                            .app_label(t(if self.editing { "Save" } else { "Start group chat" }))
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            )
    }
}

/// Ask for a folder, and hand it to `set` on the dialog.
fn choose_folder<T: 'static>(window: &mut Window, cx: &mut Context<T>, set: fn(&mut T, Option<PathBuf>)) {
    let paths = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some(t("Choose").into()),
    });
    cx.spawn_in(window, async move |this, cx| {
        let Ok(Ok(Some(paths))) = paths.await else { return };
        let Some(path) = paths.into_iter().next() else { return };
        this.update(cx, |this, cx| {
            set(this, Some(path));
            cx.notify();
        })
        .ok();
    })
    .detach();
}

/// A folder picked (or the default named), with buttons to pick another
/// and to go back to the default.
fn folder_row(
    id: &'static str,
    folder: &Option<PathBuf>,
    default: &'static str,
    choose: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    clear: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Div {
    let theme = cx.theme().clone();
    div()
        .flex()
        .items_center()
        .gap(layout::SPACE_2)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h(layout::CONTROL)
                .px(layout::SPACE_2)
                .flex()
                .items_center()
                .gap(layout::SPACE_2)
                .rounded(layout::RADIUS)
                .border_1()
                .border_color(theme.input)
                .text_size(TEXT)
                .child(Icon::new(IconName::Folder).size(ICON).flex_none().text_color(theme.muted_foreground))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .map(|this| match folder {
                            Some(folder) => this.child(folder.display().to_string()),
                            None => this.text_color(theme.muted_foreground).child(default),
                        }),
                )
                .when(folder.is_some(), |this| {
                    this.child(
                        Button::new(SharedString::from(format!("{id}-clear")))
                            .ghost()
                            .xsmall()
                            .app_icon(IconName::X)
                            .on_click(clear),
                    )
                }),
        )
        .child(
            Button::new(SharedString::from(format!("{id}-choose")))
                .outline()
                .app_label(t("Choose…"))
                .on_click(choose),
        )
}
