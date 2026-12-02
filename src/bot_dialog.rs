//! Make or edit a bot and start or edit a group chat of bots.

use crate::style::AppButtonStyle as _;

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::bot_avatars::{self, AvatarShape, AvatarStyle, ThemeColor};
use crate::bots::{self, Bot, GROUP_MAX, GROUP_MIN};
use crate::desktop_core::BotProfile;
use crate::i18n::{t, tf};
use crate::style::layout;
use crate::style::size::{ICON, TEXT};

pub const WIDTH: f32 = 520.;
pub const BOT_WIDTH: f32 = 440.;

pub enum BotDialogEvent {
    Save(BotProfile),
    Cancel,
}

pub struct BotDialog {
    bot_id: Option<String>,
    shape: Option<&'static AvatarShape>,
    color: &'static ThemeColor,
    legacy_avatar: Option<String>,
    description: String,
    name: Entity<InputState>,
    _subscription: Subscription,
}

impl EventEmitter<BotDialogEvent> for BotDialog {}

impl BotDialog {
    pub fn new(bot: Option<Bot>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (bot_id, shape, color, legacy_avatar, name, description) = match bot {
            Some(bot) => match bot_avatars::parse(&bot.avatar) {
                Some((shape, color)) => (Some(bot.id), Some(shape), color, None, bot.name, bot.description),
                None => (
                    Some(bot.id),
                    None,
                    bot_avatars::default_color(),
                    Some(bot.avatar),
                    bot.name,
                    bot.description,
                ),
            },
            None => {
                let (shape, color) = bot_avatars::pick_default(crate::threads::now_secs() as usize);
                (None, Some(shape), color, None, String::new(), String::new())
            }
        };
        let name = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(t("Name your Bot"));
            input.set_value(name, window, cx);
            input
        });
        let _subscription = cx.subscribe(&name, |this: &mut Self, _, event: &InputEvent, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => this.submit(cx),
            _ => {}
        });
        Self { bot_id, shape, color, legacy_avatar, description, name, _subscription }
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.name.update(cx, |input, cx| input.focus(window, cx));
    }

    fn name(&self, cx: &App) -> String {
        // Mentions supply their own leading @.
        self.name
            .read(cx)
            .value()
            .trim_end()
            .trim_start_matches(|ch: char| ch == '@' || ch.is_whitespace())
            .chars()
            .take(40)
            .collect()
    }

    fn encoded_avatar(&self) -> String {
        if let Some(shape) = self.shape {
            bot_avatars::encode(shape.id, self.color.id)
        } else {
            self.legacy_avatar
                .clone()
                .unwrap_or_else(|| bot_avatars::encode(bot_avatars::default_shape().id, self.color.id))
        }
    }

    fn pick_shape(&mut self, shape: &'static AvatarShape, cx: &mut Context<Self>) {
        self.shape = Some(shape);
        self.legacy_avatar = None;
        cx.notify();
    }

    fn pick_color(&mut self, color: &'static ThemeColor, cx: &mut Context<Self>) {
        self.color = color;
        if self.shape.is_none() {
            self.shape = Some(bot_avatars::default_shape());
            self.legacy_avatar = None;
        }
        cx.notify();
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let name = self.name(cx);
        if !name.is_empty() {
            cx.emit(BotDialogEvent::Save(BotProfile {
                name,
                avatar: self.encoded_avatar(),
                description: self.description.clone(),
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
        let dark = theme.is_dark();
        let ready = !self.name(cx).is_empty();
        let ring_color = theme.background.blend(theme.foreground.opacity(0.28));
        let bg_hex = bot_avatars::hsla_to_hex(theme.background);
        let ring_hex = bot_avatars::hsla_to_hex(ring_color);

        let preview: AnyElement = if let Some(shape) = self.shape {
            let image = bot_avatars::image(shape, self.color, AvatarStyle::Compact { dark });
            div()
                .size(px(96.))
                .flex()
                .items_center()
                .justify_center()
                .child(img(image).size(px(96.)).object_fit(ObjectFit::Contain))
                .into_any_element()
        } else {
            let face = self.legacy_avatar.as_deref().unwrap_or("🤖");
            bots::avatar(face, self.bot_id.as_deref().unwrap_or(face), px(88.), cx).into_any_element()
        };

        let shape_grid = div()
            .mt(px(18.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.))
            .children(bot_avatars::SHAPE_ROWS.iter().enumerate().map(|(row_ix, range)| {
                div()
                    .id(("bot-avatar-row", row_ix))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(10.))
                    .children(range.clone().map(|ix| {
                        let shape = &bot_avatars::SHAPES[ix];
                        let selected = self.shape.is_some_and(|s| s.id == shape.id);
                        let style = if selected {
                            AvatarStyle::PickerSelected {
                                bg: bg_hex.clone(),
                                border: ring_hex.clone(),
                                dark,
                            }
                        } else {
                            AvatarStyle::Picker { dark }
                        };
                        let image = bot_avatars::image(shape, self.color, style);
                        div()
                            .id(SharedString::from(format!("bot-shape-{}", shape.id)))
                            .size(px(48.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_lg()
                            .cursor_pointer()
                            .when(!selected, |this| this.hover(|this| this.opacity(0.82)))
                            .child(img(image).size(px(46.)).object_fit(ObjectFit::Contain))
                            .on_click(cx.listener(move |this, _, _, cx| this.pick_shape(shape, cx)))
                    }))
            }));

        let color_grid = div()
            .mt(px(18.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.))
            .children(bot_avatars::COLOR_ROWS.iter().enumerate().map(|(row_ix, range)| {
                div()
                    .id(("bot-color-row", row_ix))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(10.))
                    .children(range.clone().map(|ix| {
                        let color = &bot_avatars::COLORS[ix];
                        let selected = self.shape.is_some() && self.color.id == color.id;
                        div()
                            .id(SharedString::from(format!("bot-color-{}", color.id)))
                            .size(px(32.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .cursor_pointer()
                            .when(selected, |this| this.border_1().border_color(ring_color))
                            .when(!selected, |this| this.hover(|this| this.opacity(0.82)))
                            .child(
                                div()
                                    .size(px(24.))
                                    .rounded_full()
                                    .bg(rgb(color.rgb))
                                    .when(dark && color.id == "ink", |this| {
                                        this.border_1().border_color(theme.border)
                                    }),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| this.pick_color(color, cx)))
                    }))
            }));

        div()
            .flex()
            .flex_col()
            .child(div().pt(px(8.)).pb(px(14.)).flex().justify_center().child(preview))
            .child(
                Input::new(&self.name)
                    .large()
                    .text_size(TEXT)
                    .text_align(TextAlign::Center)
                    .rounded(px(10.)),
            )
            .child(shape_grid)
            .child(color_grid)
            .child(
                div()
                    .mt(px(20.))
                    .flex()
                    .justify_end()
                    .gap(layout::SPACE_2)
                    .child(
                        Button::new("bot-dialog-cancel")
                            .outline()
                            .rounded_full()
                            .px_4()
                            .app_label(t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(BotDialogEvent::Cancel))),
                    )
                    .child(
                        Button::new("bot-dialog-submit")
                            .primary()
                            .rounded_full()
                            .px_4()
                            .disabled(!ready)
                            .app_label(t(if self.bot_id.is_some() { "Save" } else { "Create" }))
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
