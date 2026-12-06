//! The composer's target menu: search the device's projects or bots and pick
//! where a new conversation runs, make a new project or bot, or chat without
//! a project.

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    input::{Input, InputEvent, InputState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::i18n::t;
use crate::style::layout;
use crate::style::size::{ICON, TEXT};
use crate::threads::project_label;

#[derive(Clone)]
pub struct BotOption {
    pub id: String,
    pub name: String,
    pub avatar: String,
}

#[derive(Clone, PartialEq, Eq)]
pub enum ProjectPickerSelection {
    Project(PathBuf),
    Bot(String),
    NoProject,
}

pub enum ProjectPickerEvent {
    /// Work in this project; `None` works in none (Chats only).
    Pick(Option<PathBuf>),
    /// Send the message to this bot's private chat.
    PickBot(String),
    /// Make a new project.
    New,
    /// Make a new bot.
    NewBot,
}

pub struct ProjectPicker {
    input: Entity<InputState>,
    projects: Vec<PathBuf>,
    bots: Vec<BotOption>,
    bots_enabled: bool,
    selected: ProjectPickerSelection,
    _subscription: Subscription,
}

impl EventEmitter<ProjectPickerEvent> for ProjectPicker {}

impl ProjectPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search projects…")));
        let _subscription = cx.subscribe(&input, |this: &mut Self, _, event: &InputEvent, cx| match event {
            InputEvent::Change => cx.notify(),
            // Enter picks the first visible match.
            InputEvent::PressEnter { .. } => {
                let picked = this
                    .matching_projects(cx)
                    .into_iter()
                    .next()
                    .map(|p| ProjectPickerEvent::Pick(Some(p)))
                    .or_else(|| {
                        this.matching_bots(cx)
                            .into_iter()
                            .next()
                            .map(|b| ProjectPickerEvent::PickBot(b.id))
                    });
                if let Some(event) = picked {
                    cx.emit(event);
                }
            }
            _ => {}
        });
        Self {
            input,
            projects: Vec::new(),
            bots: Vec::new(),
            bots_enabled: false,
            selected: ProjectPickerSelection::NoProject,
            _subscription,
        }
    }

    /// What to list as the menu opens: a fresh search, focused.
    pub fn open(
        &mut self,
        projects: Vec<PathBuf>,
        bots: Vec<BotOption>,
        bots_enabled: bool,
        selected: ProjectPickerSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = if bots_enabled && !bots.is_empty() {
            t("Search projects or bots…")
        } else {
            t("Search projects…")
        };
        self.projects = projects;
        self.bots = bots;
        self.bots_enabled = bots_enabled;
        self.selected = selected;
        self.input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, window, cx);
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn matching_projects(&self, cx: &App) -> Vec<PathBuf> {
        let query = self.input.read(cx).value().trim().to_lowercase();
        self.projects
            .iter()
            .filter(|p| query.is_empty() || project_label(p).to_lowercase().contains(&query))
            .cloned()
            .collect()
    }

    fn matching_bots(&self, cx: &App) -> Vec<BotOption> {
        if !self.bots_enabled {
            return Vec::new();
        }
        let query = self.input.read(cx).value().trim().to_lowercase();
        self.bots
            .iter()
            .filter(|b| query.is_empty() || b.name.to_lowercase().contains(&query))
            .cloned()
            .collect()
    }
}

impl Render for ProjectPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let row = |id: ElementId, checked: bool| {
            div()
                .id(id)
                .h(px(32.))
                .flex_none()
                .px(layout::SPACE_2)
                .flex()
                .items_center()
                .gap(layout::SPACE_2)
                .rounded(layout::RADIUS)
                .cursor_pointer()
                .text_size(TEXT)
                .when(checked, |this| this.bg(theme.list_active))
                .when(!checked, |this| this.hover(|this| this.bg(theme.list_hover)))
        };
        let section_header = |label: &'static str| {
            div()
                .px(layout::SPACE_2)
                .py(px(2.))
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(t(label))
        };
        let divider = || div().my(layout::SPACE_1).h(px(1.)).flex_none().bg(theme.border);
        let icon = |name: IconName| Icon::new(name).size(ICON).flex_none().text_color(theme.muted_foreground);

        let searching = !self.input.read(cx).value().trim().is_empty();
        let has_any_bots = self.bots_enabled && !self.bots.is_empty();
        let projects = self.matching_projects(cx);
        let bots = self.matching_bots(cx);
        let show_projects = !searching || !projects.is_empty();
        let show_bots = self.bots_enabled && (!searching || !bots.is_empty());
        let show_headers = self.bots_enabled && (!searching || (show_projects && show_bots));

        let mut list = div()
            .id("project-picker-list")
            .max_h(px(360.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(2.));

        if searching && projects.is_empty() && bots.is_empty() {
            list = list.child(
                div()
                    .px(layout::SPACE_2)
                    .py(layout::SPACE_2)
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(if has_any_bots {
                        t("No matching projects or bots")
                    } else {
                        t("No matching projects")
                    }),
            );
        } else {
            let mut rendered_any = false;
            if show_projects {
                if show_headers {
                    list = list.child(section_header("Projects"));
                }
                if !searching {
                    list = list.child(
                        row("new-project".into(), false)
                            .child(icon(IconName::FolderPlus))
                            .child(div().flex_1().child(t("New project")))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ProjectPickerEvent::New))),
                    );
                }
                for (ix, project) in projects.iter().enumerate() {
                    let selected = matches!(&self.selected, ProjectPickerSelection::Project(p) if p == project);
                    let pick = project.clone();
                    list = list.child(
                        row(("project-pick", ix).into(), selected)
                            .child(icon(IconName::Folder))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(project_label(project)),
                            )
                            .when(selected, |this| {
                                this.child(Icon::new(IconName::Check).size(ICON).flex_none().text_color(theme.primary))
                            })
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(ProjectPickerEvent::Pick(Some(pick.clone()))))),
                    );
                }
                rendered_any = true;
            }

            if !searching {
                if rendered_any {
                    list = list.child(divider());
                }
                let chats_only = self.selected == ProjectPickerSelection::NoProject;
                list = list.child(
                    row("no-project".into(), chats_only)
                        .child(icon(IconName::MessageCircle))
                        .child(div().flex_1().child(t("Chats only")))
                        .when(chats_only, |this| {
                            this.child(Icon::new(IconName::Check).size(ICON).flex_none().text_color(theme.primary))
                        })
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(ProjectPickerEvent::Pick(None)))),
                );
                rendered_any = true;
            }

            if show_bots {
                if rendered_any {
                    list = list.child(divider());
                }
                if show_headers {
                    list = list.child(section_header("Bots"));
                }
                if !searching {
                    list = list.child(
                        row("new-bot".into(), false)
                            .child(icon(IconName::Plus))
                            .child(div().flex_1().child(t("New Bot")))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(ProjectPickerEvent::NewBot))),
                    );
                }
                for (ix, bot) in bots.iter().enumerate() {
                    let selected = matches!(&self.selected, ProjectPickerSelection::Bot(id) if id == &bot.id);
                    let bot_id = bot.id.clone();
                    list = list.child(
                        row(("bot-pick", ix).into(), selected)
                            .child(crate::bots::avatar(&bot.avatar, &bot.id, px(18.), cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(bot.name.clone()),
                            )
                            .when(selected, |this| {
                                this.child(Icon::new(IconName::Check).size(ICON).flex_none().text_color(theme.primary))
                            })
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(ProjectPickerEvent::PickBot(bot_id.clone())))),
                    );
                }
            }
        }

        div()
            .w(px(260.))
            .p(layout::SPACE_2)
            .flex()
            .flex_col()
            .gap(layout::SPACE_2)
            .child(
                // Like the model picker's: no box, a rule under it.
                div().pb(px(4.)).border_b_1().border_color(theme.border).child(
                    Input::new(&self.input)
                        .small()
                        .text_size(TEXT)
                        .appearance(false)
                        .prefix(Icon::new(IconName::Search).size(ICON).text_color(theme.muted_foreground)),
                ),
            )
            .child(list)
    }
}
