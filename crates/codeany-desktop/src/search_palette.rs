//! Search for commands, threads, and projects.

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon,
    input::{Input, InputEvent, InputState},
    kbd::Kbd,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::i18n::{t, tf};
use crate::style::AppButtonStyle as _;
use crate::style::size::{ICON, TEXT};

pub const WIDTH: f32 = 560.;
/// The tallest the palette grows; its top stays put as results change.
pub const MAX_HEIGHT: f32 = 560.;

pub enum Target {
    Action(Box<dyn Action>),
    Thread(u64),
    Project(PathBuf),
    Bot(String),
    Group(u64),
    TerminalTab(String),
    OpenTerminalMode,
    ChooseThreadProject,
    NewThreadInProject(Option<PathBuf>),
    NewProject,
    ChangeTheme,
}

impl Clone for Target {
    fn clone(&self) -> Self {
        match self {
            Target::Action(action) => Target::Action(action.boxed_clone()),
            Target::Thread(id) => Target::Thread(*id),
            Target::Project(path) => Target::Project(path.clone()),
            Target::Bot(id) => Target::Bot(id.clone()),
            Target::Group(id) => Target::Group(*id),
            Target::TerminalTab(id) => Target::TerminalTab(id.clone()),
            Target::OpenTerminalMode => Target::OpenTerminalMode,
            Target::ChooseThreadProject => Target::ChooseThreadProject,
            Target::NewThreadInProject(path) => Target::NewThreadInProject(path.clone()),
            Target::NewProject => Target::NewProject,
            Target::ChangeTheme => Target::ChangeTheme,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchTab {
    All,
    Threads,
    Projects,
    Bots,
    Commands,
}

impl SearchTab {
    const ALL: [Self; 5] = [
        Self::All,
        Self::Threads,
        Self::Projects,
        Self::Bots,
        Self::Commands,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Threads => "Chats",
            Self::Projects => "Projects",
            Self::Bots => "Bots",
            Self::Commands => "Commands",
        }
    }

    fn empty_label(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Threads => Some("No threads yet"),
            Self::Projects => Some("No projects yet"),
            Self::Bots => Some("No bots yet"),
            Self::Commands => None,
        }
    }

    fn step(self, delta: isize) -> Self {
        let len = Self::ALL.len() as isize;
        let idx = Self::ALL.iter().position(|&t| t == self).unwrap_or(0) as isize;
        Self::ALL[(idx + delta).rem_euclid(len) as usize]
    }
}

pub struct Item {
    pub icon: IconName,
    pub agent: Option<String>,
    /// `(avatar, bot_id)` for rendering a bot's mascot/emoji avatar.
    pub bot_avatar: Option<(String, String)>,
    pub label: String,
    /// Second-line context for threads/bots, right-aligned context for projects.
    pub detail: Option<String>,
    pub shortcut: Option<Kbd>,
    pub target: Target,
    /// Newer first among equal matches.
    pub updated_at: u64,
}

struct Row {
    item: usize,
    heading: Option<&'static str>,
}

pub enum SearchPaletteEvent {
    Pick(Target),
    Back,
}

impl EventEmitter<SearchPaletteEvent> for SearchPalette {}

pub struct SearchPalette {
    input: Entity<InputState>,
    previous: Option<Entity<Self>>,
    tab: SearchTab,
    commands: Vec<Item>,
    /// None when choosing a project for a new thread.
    quick_actions: Option<usize>,
    others: Vec<Item>,
    /// Indices into `commands` then `others` (offset by commands.len()).
    rows: Vec<Row>,
    selected: usize,
    scroll: ScrollHandle,
    _subscription: Subscription,
}

impl SearchPalette {
    pub fn new(
        commands: Vec<Item>,
        quick_actions: Option<usize>,
        others: Vec<Item>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t(if quick_actions.is_some() {
                "Run a command, or search threads, projects, and bots…"
            } else {
                "Search projects…"
            }))
        });
        let subscription =
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => this.filter(cx),
                    InputEvent::PressEnter { .. } => this.confirm(cx),
                    _ => {}
                },
            );
        let mut this = Self {
            input,
            previous: None,
            tab: SearchTab::All,
            commands,
            quick_actions,
            others,
            rows: Vec::new(),
            selected: 0,
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        };
        this.filter(cx);
        this
    }

    pub fn with_previous(mut self, previous: Entity<Self>) -> Self {
        self.previous = Some(previous);
        self
    }

    pub fn previous(&self) -> Option<Entity<Self>> {
        self.previous.clone()
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.input.read(cx).focus_handle(cx).focus(window, cx);
    }

    fn item(&self, ix: usize) -> &Item {
        match ix.checked_sub(self.commands.len()) {
            Some(other) => &self.others[other],
            None => &self.commands[ix],
        }
    }

    fn query(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_lowercase()
    }

    fn set_tab(&mut self, tab: SearchTab, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            self.filter(cx);
        }
    }

    fn filter(&mut self, cx: &mut Context<Self>) {
        let query = self.query(cx);
        let mut commands = Vec::new();
        let mut threads = Vec::new();
        let mut projects = Vec::new();
        let mut bots = Vec::new();
        for (ix, item) in self.commands.iter().chain(&self.others).enumerate() {
            let relevance = if query.is_empty() {
                0
            } else {
                score_item(item, &query)
            };
            if relevance < 0 {
                continue;
            }
            let group = match item.target {
                Target::Thread(_) => &mut threads,
                Target::Project(_) => &mut projects,
                Target::NewThreadInProject(Some(_)) if self.quick_actions.is_none() => {
                    &mut projects
                }
                Target::Bot(_) | Target::Group(_) => &mut bots,
                _ => &mut commands,
            };
            group.push((relevance, item.updated_at, ix));
        }
        for group in [&mut commands, &mut threads, &mut projects, &mut bots] {
            group.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        }
        let groups: Vec<(Option<&'static str>, Vec<(i32, u64, usize)>)> = if self.quick_actions.is_none() {
            vec![
                (Some("Project results"), projects),
                (Some("Quick actions"), commands),
                (Some("Thread results"), threads),
            ]
        } else {
            match self.tab {
                SearchTab::All if query.is_empty() => {
                    commands.truncate(self.quick_actions.unwrap_or_default());
                    threads.truncate(5);
                    projects.truncate(3);
                    bots.truncate(4);
                    vec![
                        (Some("Quick actions"), commands),
                        (Some("Recent threads"), threads),
                        (Some("Recent projects"), projects),
                        (Some("Recent bots"), bots),
                    ]
                }
                SearchTab::All => vec![
                    (Some("Thread results"), threads),
                    (Some("Project results"), projects),
                    (Some("Bot results"), bots),
                    (Some("Command results"), commands),
                ],
                SearchTab::Threads => vec![(None, threads)],
                SearchTab::Projects => vec![(None, projects)],
                SearchTab::Bots => vec![(None, bots)],
                SearchTab::Commands => vec![(None, commands)],
            }
        };
        self.rows = groups
            .into_iter()
            .flat_map(|(heading, group)| {
                group
                    .into_iter()
                    .enumerate()
                    .map(move |(index, (_, _, item))| Row {
                        item,
                        heading: (index == 0).then_some(heading).flatten(),
                    })
            })
            .collect();
        self.selected = 0;
        self.scroll.scroll_to_item(0);
        cx.notify();
    }

    fn select(&mut self, selected: usize, cx: &mut Context<Self>) {
        self.selected = selected;
        let headers = self
            .rows
            .iter()
            .take(selected + 1)
            .filter(|row| row.heading.is_some())
            .count();
        self.scroll.scroll_to_item(selected + headers);
        cx.notify();
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.get(self.selected) {
            cx.emit(SearchPaletteEvent::Pick(self.item(row.item).target.clone()));
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let last = self.rows.len().saturating_sub(1);
        match event.keystroke.key.as_str() {
            "up" => self.select(self.selected.saturating_sub(1), cx),
            "down" => self.select((self.selected + 1).min(last), cx),
            "tab" if self.quick_actions.is_some() => {
                let delta = if event.keystroke.modifiers.shift { -1 } else { 1 };
                self.set_tab(self.tab.step(delta), cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }
}

/// Exact, prefix, then substring on label, else substring on detail; -1 for no match.
fn score_item(item: &Item, query: &str) -> i32 {
    let label_score = score(&item.label, query);
    if label_score >= 0 {
        return label_score;
    }
    if item
        .detail
        .as_deref()
        .is_some_and(|detail| detail.to_lowercase().contains(query))
    {
        return 10;
    }
    -1
}

/// Exact, prefix, then substring; -1 for no match.
fn score(label: &str, query: &str) -> i32 {
    let label = label.to_lowercase();
    if label == query {
        100
    } else if label.starts_with(query) {
        60
    } else if label.contains(query) {
        30
    } else {
        -1
    }
}

impl Render for SearchPalette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let query = self.query(cx);
        let show_tabs = self.quick_actions.is_some();
        let header_height = if show_tabs { px(78.) } else { px(41.) };
        let max_list = (window.viewport_size().height * 0.7).min(px(MAX_HEIGHT)) - header_height;
        let dim = theme.muted_foreground;

        let rows = self.rows.iter().enumerate().flat_map(|(n, row)| {
            let item = self.item(row.item);
            let active = n == self.selected;
            let title = div().flex_1().min_w_0().text_size(TEXT).truncate().child(
                if item.label.is_empty() {
                    t("(untitled)").into()
                } else {
                    item.label.clone()
                },
            );
            let content = if let Some(agent) = &item.agent {
                let icon_size = crate::style::size::icon_pixels(cx);
                let icon_gap = px(10.);
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(icon_gap)
                            .child(
                                div()
                                    .flex_none()
                                    .child(crate::agent_icons::agent_icon(agent, icon_size, cx)),
                            )
                            .child(title)
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(TEXT)
                                    .text_color(dim)
                                    .child(crate::threads::relative_time(item.updated_at)),
                            ),
                    )
                    .children(item.detail.clone().map(|detail| {
                        div()
                            .pl(icon_size + icon_gap)
                            .text_size(rems(0.875))
                            .text_color(dim)
                            .truncate()
                            .child(detail)
                    }))
                    .into_any_element()
            } else if let Some((avatar, bot_id)) = &item.bot_avatar {
                let icon_size = px(20.);
                let icon_gap = px(10.);
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(icon_gap)
                            .child(
                                div()
                                    .flex_none()
                                    .child(crate::bots::avatar(avatar, bot_id, icon_size, cx)),
                            )
                            .child(title)
                            .when(item.updated_at > 0, |this| {
                                this.child(
                                    div()
                                        .flex_none()
                                        .text_size(TEXT)
                                        .text_color(dim)
                                        .child(crate::threads::relative_time(item.updated_at)),
                                )
                            }),
                    )
                    .children(item.detail.clone().map(|detail| {
                        div()
                            .pl(icon_size + icon_gap)
                            .text_size(rems(0.875))
                            .text_color(dim)
                            .truncate()
                            .child(detail)
                    }))
                    .into_any_element()
            } else if matches!(item.target, Target::Group(_)) {
                let icon_size = crate::style::size::icon_pixels(cx);
                let icon_gap = px(10.);
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(icon_gap)
                            .child(Icon::new(item.icon).size(ICON).flex_none().text_color(dim))
                            .child(title)
                            .when(item.updated_at > 0, |this| {
                                this.child(
                                    div()
                                        .flex_none()
                                        .text_size(TEXT)
                                        .text_color(dim)
                                        .child(crate::threads::relative_time(item.updated_at)),
                                )
                            }),
                    )
                    .children(item.detail.clone().map(|detail| {
                        div()
                            .pl(icon_size + icon_gap)
                            .text_size(rems(0.875))
                            .text_color(dim)
                            .truncate()
                            .child(detail)
                    }))
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(px(10.))
                    .child(Icon::new(item.icon).size(ICON).flex_none().text_color(dim))
                    .child(title)
                    .when_some(item.detail.clone(), |this, detail| {
                        this.child(
                            div()
                                .max_w(relative(0.38))
                                .min_w_0()
                                .text_size(TEXT)
                                .text_color(dim)
                                .truncate()
                                .child(detail),
                        )
                    })
                    .into_any_element()
            };
            let entry = div()
                .id(("search-row", row.item))
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .py(px(8.))
                .rounded(px(8.))
                .cursor_pointer()
                .when(active, |this| this.bg(theme.primary.opacity(0.14)))
                .on_mouse_move(cx.listener(move |this, _, _, cx| {
                    if this.selected != n {
                        this.selected = n;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected = n;
                    this.confirm(cx);
                }))
                .child(content)
                .when(matches!(item.target, Target::ChooseThreadProject), |this| {
                    this.child(
                        Icon::new(IconName::ChevronRight)
                            .size(ICON)
                            .flex_none()
                            .text_color(dim),
                    )
                })
                .when_some(item.shortcut.clone(), |this, shortcut| {
                    this.child(
                        div()
                            .flex_none()
                            .text_size(TEXT)
                            .text_color(if active { theme.foreground } else { dim })
                            .child(shortcut.outline().text_size(TEXT)),
                    )
                });
            let heading = row.heading.map(|label| {
                div()
                    .px(px(10.))
                    .pt(px(7.))
                    .pb(px(4.))
                    .text_size(TEXT)
                    .text_color(dim)
                    .child(t(label))
                    .into_any_element()
            });
            heading
                .into_iter()
                .chain(std::iter::once(entry.into_any_element()))
        });

        div()
            .key_context("SearchPalette")
            .capture_key_down(cx.listener(Self::on_key_down))
            .w_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px(px(14.))
                    .py(px(10.))
                    .border_b_1()
                    .border_color(theme.border)
                    .text_size(TEXT)
                    .when(self.previous.is_none(), |this| {
                        this.child(crate::icons::search().size(ICON).text_color(dim))
                    })
                    .when(self.previous.is_some(), |this| {
                        this.child(
                            crate::style::chrome_button("search-back")
                                .child(Icon::new(IconName::ArrowLeft).size(ICON).text_color(dim))
                                .accessibility_label(t("Back"))
                                .on_click(
                                    cx.listener(|_, _, _, cx| cx.emit(SearchPaletteEvent::Back)),
                                )
                                .app_tooltip(t("Back")),
                        )
                    })
                    .child(Input::new(&self.input).text_size(TEXT).appearance(false)),
            )
            .when(show_tabs, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .px(px(12.))
                        .py(px(6.))
                        .border_b_1()
                        .border_color(theme.border)
                        .children(SearchTab::ALL.into_iter().map(|tab| {
                            let active = self.tab == tab;
                            div()
                                .id(SharedString::from(format!("search-tab-{}", tab.label())))
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(px(6.))
                                .text_size(rems(0.875))
                                .cursor_pointer()
                                .when(active, |el| {
                                    el.bg(theme.primary.opacity(0.14))
                                        .text_color(theme.foreground)
                                        .font_weight(FontWeight::MEDIUM)
                                })
                                .when(!active, |el| {
                                    el.text_color(dim)
                                        .hover(|el| el.bg(theme.list_hover).text_color(theme.foreground))
                                })
                                .child(t(tab.label()))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.set_tab(tab, cx);
                                    this.focus(window, cx);
                                }))
                        })),
                )
            })
            .child(
                div()
                    .id("search-results")
                    .track_scroll(&self.scroll)
                    .max_h(max_list)
                    .overflow_y_scroll()
                    .p(px(6.))
                    .when(self.rows.is_empty(), |this| {
                        let empty = if !query.is_empty() {
                            Some(tf(
                                "No matches for \"{query}\".",
                                &[("query", self.input.read(cx).value().trim().to_string())],
                            ))
                        } else {
                            self.tab.empty_label().map(|label| t(label).to_string())
                        };
                        this.when_some(empty, |this, text| {
                            this.child(
                                div()
                                    .py(px(20.))
                                    .text_center()
                                    .text_size(TEXT)
                                    .text_color(dim)
                                    .child(text),
                            )
                        })
                    })
                    .children(rows),
            )
    }
}

pub fn thread_item(thread: &crate::threads::Thread, detail: String) -> Item {
    Item {
        icon: IconName::MessageSquare,
        agent: Some(thread.agent.clone()),
        bot_avatar: None,
        label: thread.title.clone(),
        detail: Some(detail),
        shortcut: None,
        target: Target::Thread(thread.id),
        updated_at: thread.updated_at,
    }
}

pub fn bot_item(bot: &crate::bots::Bot, detail: Option<String>, updated_at: u64) -> Item {
    Item {
        icon: IconName::Bot,
        agent: None,
        bot_avatar: Some((bot.avatar.clone(), bot.id.clone())),
        label: bot.name.clone(),
        detail,
        shortcut: None,
        target: Target::Bot(bot.id.clone()),
        updated_at,
    }
}

pub fn group_item(thread_id: u64, title: String, detail: Option<String>, updated_at: u64) -> Item {
    Item {
        icon: IconName::Users,
        agent: None,
        bot_avatar: None,
        label: title,
        detail,
        shortcut: None,
        target: Target::Group(thread_id),
        updated_at,
    }
}

pub fn terminal_tab_item(
    tab_id: String,
    title: String,
    group: Option<String>,
    cwd: Option<PathBuf>,
) -> Item {
    let mut parts = Vec::new();
    if let Some(group) = group.filter(|g| !g.is_empty() && g != &title) {
        parts.push(group);
    }
    if let Some(path) = cwd {
        let label = crate::threads::project_label(&path);
        if !label.is_empty() && parts.last().map(String::as_str) != Some(label.as_str()) {
            parts.push(label);
        }
    }
    Item {
        icon: IconName::SquareTerminal,
        agent: None,
        bot_avatar: None,
        label: title,
        detail: (!parts.is_empty()).then(|| parts.join(" · ")),
        shortcut: None,
        target: Target::TerminalTab(tab_id),
        updated_at: 0,
    }
}

pub fn project_item(path: &PathBuf, updated_at: u64) -> Item {
    Item {
        icon: IconName::Folder,
        agent: None,
        bot_avatar: None,
        label: crate::threads::project_label(path),
        detail: Some(path.display().to_string()),
        shortcut: None,
        target: Target::Project(path.clone()),
        updated_at,
    }
}

#[cfg(test)]
mod tests {
    use super::{Item, SearchTab, Target, score_item};
    use gpui_kit::assets::IconName;
    use std::path::PathBuf;

    #[test]
    fn search_tab_steps_cyclically() {
        assert_eq!(SearchTab::All.step(1), SearchTab::Threads);
        assert_eq!(SearchTab::Commands.step(1), SearchTab::All);
        assert_eq!(SearchTab::All.step(-1), SearchTab::Commands);
    }

    #[test]
    fn score_item_prefers_label_and_falls_back_to_detail() {
        let item = Item {
            icon: IconName::Folder,
            agent: None,
            bot_avatar: None,
            label: "codeany-desktop".into(),
            detail: Some("/Users/dev/work/codeany-desktop".into()),
            shortcut: None,
            target: Target::Project(PathBuf::from("/Users/dev/work/codeany-desktop")),
            updated_at: 0,
        };
        assert_eq!(score_item(&item, "codeany-desktop"), 100);
        assert_eq!(score_item(&item, "codeany"), 60);
        assert_eq!(score_item(&item, "desktop"), 30);
        assert_eq!(score_item(&item, "/users/dev"), 10);
        assert_eq!(score_item(&item, "nonexistent"), -1);
    }
}
