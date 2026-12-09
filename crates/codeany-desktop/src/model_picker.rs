//! Choosing an agent, model and reasoning effort: a rail of agents (and
//! starred models), a searchable model list, and the efforts the highlighted
//! model offers.

use std::collections::HashMap;

use agl::protocol::AgentInfo;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{
    agent_icons::agent_icon,
    agl_bridge::{self, ModelInfo},
    threads::agent_name,
};
use crate::i18n::{t, tf};
use crate::style::AppButtonStyle as _;
use crate::style::size::{ICON, TEXT};

/// Models shown before "More models"; the rest stay folded.
const MAIN_MODELS: usize = 5;

actions!(model_picker, [Pick1, Pick2, Pick3, Pick4, Pick5, Pick6, Pick7, Pick8, Pick9]);

pub fn init(cx: &mut App) {
    // ⌘ on macOS, Ctrl elsewhere.
    let picks: [Box<dyn Action>; 9] = [
        Box::new(Pick1), Box::new(Pick2), Box::new(Pick3),
        Box::new(Pick4), Box::new(Pick5), Box::new(Pick6),
        Box::new(Pick7), Box::new(Pick8), Box::new(Pick9),
    ];
    let context = KeyBindingContextPredicate::parse("ModelPicker").ok().map(std::rc::Rc::new);
    let bindings: Vec<KeyBinding> = picks
        .into_iter()
        .enumerate()
        .filter_map(|(ix, action)| {
            KeyBinding::load(&format!("secondary-{}", ix + 1), action, context.clone(), false, None, cx).ok()
        })
        .collect();
    cx.bind_keys(bindings);
}

/// One machine offered in the ModelPicker's runner-device switcher.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunnerDevice {
    /// Device id from this window's perspective (`None` = this device).
    pub id: Option<String>,
    pub name: String,
    /// Whether this device holds the thread's project folder.
    pub is_project_device: bool,
    pub online: bool,
}

pub enum ModelPickerEvent {
    /// `effort` is `None` when only the model was picked: keep the effort.
    /// `done` closes the picker: an effort was picked, or the model has none
    /// to pick, so there is nothing left to choose.
    Select { agent: String, model: Option<String>, effort: Option<Option<String>>, done: bool },
    /// Preview and pick an agent/model running on another connected device
    /// (Split Execution: project stays on its machine, agent runs on `machine`).
    SelectRunnerDevice(Option<String>),
    ToggleFavorite { agent: String, model: String },
    /// Open a terminal on `machine` (`None` = this device), optionally running
    /// `command` (e.g. an agent's login CLI).
    SignIn { machine: Option<String>, command: Option<String> },
    /// Open Settings → Agents for `machine` (`None` = this device).
    OpenAgentSettings(Option<String>),
}

/// Whether listing models failed because the agent is not signed in.
fn needs_sign_in(error: &str) -> bool {
    let error = error.to_lowercase();
    ["auth", "login", "log in", "logged in", "sign in", "signed in", "unauthorized", "401", "credential", "api key"]
        .iter()
        .any(|word| error.contains(word))
}


enum Models {
    Loading,
    Ready(Vec<ModelInfo>),
    Failed(String),
}

/// What the list shows: starred models, or one agent's.
#[derive(Clone, PartialEq)]
enum Tab {
    Favorites,
    Agent(String),
}

#[derive(Clone)]
struct Row {
    agent: String,
    model: ModelInfo,
}

pub struct ModelPicker {
    /// The machine the agents run on (a nex device id); `None` is this one.
    machine: Option<String>,
    /// Candidate runner devices when Split Execution is available.
    runner_devices: Vec<RunnerDevice>,
    /// Whether the inline runner-device selector dropdown is open.
    runner_menu_open: bool,
    agents_loading: bool,
    agents: Vec<AgentInfo>,
    models: HashMap<String, Models>,
    tab: Tab,
    favorites: Vec<(String, String)>,
    current: (String, Option<String>),
    effort: Option<String>,
    query: Entity<InputState>,
    highlighted: usize,
    /// A model was just picked: its efforts stay on the right while the
    /// pointer crosses other rows on the way there.
    locked: bool,
    show_more: bool,
    models_rev: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ModelPickerEvent> for ModelPicker {}

/// A model's name as people know it: "Claude Opus 5.5" rather than "Opus".
pub fn model_display_name(agent: &str, model: &ModelInfo) -> String {
    let name = if model.name.is_empty() { &model.id } else { &model.name };
    // Claude lists `Opus` with "Opus 5.5 · Best for …" as its description.
    let headline = model.description.split(" · ").next().unwrap_or("");
    if agent == "claude" && !name.contains('(') && headline.starts_with(name.as_str()) {
        return format!("Claude {headline}");
    }
    name.trim().trim_end_matches('\u{200b}').to_string()
}

impl ModelPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search models…")));
        let subscriptions = vec![cx.subscribe(&query, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                this.highlighted = 0;
                this.locked = false;
                // Searching covers every agent, so load them all.
                let ids: Vec<String> = this.agents.iter().map(|a| a.id.clone()).collect();
                for id in ids {
                    this.ensure_models(&id, cx);
                }
                cx.notify();
            }
            InputEvent::PressEnter { .. } => this.pick(this.highlighted, cx),
            _ => {}
        })];
        Self {
            agents: Vec::new(),
            machine: None,
            runner_devices: Vec::new(),
            runner_menu_open: false,
            agents_loading: false,
            models: HashMap::new(),
            tab: Tab::Favorites,
            favorites: Vec::new(),
            current: (String::new(), None),
            effort: None,
            query,
            highlighted: 0,
            locked: false,
            show_more: false,
            models_rev: 0,
            _subscriptions: subscriptions,
        }
    }

    pub fn models_rev(&self) -> u64 {
        self.models_rev
    }

    /// Installed agents, from agl's detection.
    /// Agents and models come from another machine from now on.
    pub fn set_machine(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
        if self.machine != machine {
            self.machine = machine;
            self.agents.clear();
            self.models.clear();
            self.agents_loading = true;
            cx.notify();
        }
    }

    pub fn set_runner_devices(&mut self, devices: Vec<RunnerDevice>, cx: &mut Context<Self>) {
        if self.runner_devices != devices {
            self.runner_devices = devices;
            if self.runner_devices.len() <= 1 {
                self.runner_menu_open = false;
            }
            cx.notify();
        }
    }

    pub fn set_agents_loading(&mut self, loading: bool, cx: &mut Context<Self>) {
        if self.agents_loading != loading {
            self.agents_loading = loading;
            cx.notify();
        }
    }

    pub fn set_agents(&mut self, agents: &[AgentInfo], cx: &mut Context<Self>) {
        self.agents = agents.iter().filter(|a| a.available).cloned().collect();
        self.agents_loading = false;
        // When switching runner device, ensure the active tab points to an
        // available agent on the newly selected machine.
        if let Tab::Agent(active) = &self.tab {
            if !self.agents.iter().any(|a| &a.id == active)
                && let Some(first) = self.agents.first()
            {
                let first_id = first.id.clone();
                self.tab = Tab::Agent(first_id.clone());
                self.highlighted = 0;
                self.ensure_models(&first_id, cx);
            }
        }
        cx.notify();
    }

    pub fn set_favorites(&mut self, favorites: Vec<(String, String)>, cx: &mut Context<Self>) {
        self.favorites = favorites;
        if self.tab == Tab::Favorites {
            self.highlighted = self.highlighted.min(self.favorites.len().saturating_sub(1));
        }
        cx.notify();
    }

    /// Prepare to show, on the current agent's models.
    pub fn open(
        &mut self,
        agent: String,
        model: Option<String>,
        effort: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tab = Tab::Agent(agent.clone());
        self.current = (agent.clone(), model);
        self.effort = effort;
        self.runner_menu_open = false;
        self.show_more = false;
        self.locked = false;
        self.highlighted = self.current_index(cx).unwrap_or(0);
        self.query.update(cx, |query, cx| {
            query.set_value("", window, cx);
            query.focus(window, cx);
        });
        if !agent.is_empty() {
            if matches!(self.models.get(&agent), Some(Models::Ready(m)) if m.is_empty())
                || matches!(self.models.get(&agent), Some(Models::Failed(_)))
            {
                self.models.remove(&agent);
            }
            self.ensure_models(&agent, cx);
        }
        cx.notify();
    }

    /// The agent's models, once loaded.
    pub fn models(&self, agent: &str) -> Option<&[ModelInfo]> {
        match self.models.get(agent) {
            Some(Models::Ready(models)) => Some(models),
            _ => None,
        }
    }

    pub fn ensure_models(&mut self, agent: &str, cx: &mut Context<Self>) {
        if self.models.contains_key(agent) {
            return;
        }
        self.models.insert(agent.to_string(), Models::Loading);
        let id = agent.to_string();
        let machine = self.machine.clone();
        let bin_path = self.agents.iter().find(|a| a.id == id).and_then(|a| a.path.clone());
        let models = agl_bridge::backend(machine.as_deref()).list_models(&id, bin_path);
        cx.spawn(async move |this, cx| {
            let result = models.await;
            this.update(cx, |this, cx| {
                // Switched machines meanwhile: these are the other one's.
                if this.machine != machine {
                    return;
                }
                let models = match result {
                    Ok(models) => Models::Ready(models),
                    Err(err) => Models::Failed(format!("{err:#}")),
                };
                this.models.insert(id, models);
                this.models_rev = this.models_rev.wrapping_add(1);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// List the agent's models again, e.g. after signing in.
    fn reload_models(&mut self, agent: &str, cx: &mut Context<Self>) {
        self.models.remove(agent);
        self.ensure_models(agent, cx);
        cx.notify();
    }

    /// How to sign in to an agent from a terminal on its device: its CLI, which
    /// asks to sign in when it has no credentials.
    fn sign_in_command(&self, agent: &str) -> Option<String> {
        let path = self.agents.iter().find(|a| a.id == agent)?.path.clone()?;
        let base = crate::agl_bridge::agent_base(agent);
        let args: &[&str] = match base.as_str() {
            "codex" | "kiro" => &["login"],
            _ => &[],
        };
        Some(crate::terminal::shell_command_for(self.machine.as_deref(), &path, args, &[]))
    }

    fn agent_label(&self, id: &str) -> String {
        self.agents
            .iter()
            .find(|a| a.id == id)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| agent_name(id))
    }

    fn is_favorite(&self, agent: &str, model: &str) -> bool {
        self.favorites.iter().any(|(a, m)| a == agent && m == model)
    }

    /// The rows on screen, in order, and how many models are folded away.
    fn rows(&self, cx: &App) -> (Vec<Row>, usize) {
        let query = self.query.read(cx).value().trim().to_lowercase();
        if !query.is_empty() {
            let rows = self
                .agents
                .iter()
                .filter_map(|agent| Some((agent, self.models(&agent.id)?)))
                .flat_map(|(agent, models)| {
                    models.iter().map(|model| Row {
                        agent: agent.id.clone(),
                        model: model.clone(),
                    })
                })
                .filter(|row| {
                    let name = model_display_name(&row.agent, &row.model).to_lowercase();
                    name.contains(&query)
                        || row.model.id.to_lowercase().contains(&query)
                        || self.agent_label(&row.agent).to_lowercase().contains(&query)
                })
                .collect();
            return (rows, 0);
        }
        match &self.tab {
            Tab::Favorites => {
                let rows = self
                    .favorites
                    .iter()
                    .map(|(agent, id)| Row {
                        agent: agent.clone(),
                        model: self
                            .models(agent)
                            .and_then(|models| models.iter().find(|m| &m.id == id).cloned())
                            .unwrap_or_else(|| ModelInfo {
                                id: id.clone(),
                                name: id.clone(),
                                description: String::new(),
                                efforts: Vec::new(),
                                default: false,
                            }),
                    })
                    .collect();
                (rows, 0)
            }
            Tab::Agent(agent) => {
                let models = self.models(agent).unwrap_or_default();
                let mut rows: Vec<Row> = models
                    .iter()
                    .map(|model| Row {
                        agent: agent.clone(),
                        model: model.clone(),
                    })
                    .collect();
                let folded = rows.len().saturating_sub(MAIN_MODELS);
                if !self.show_more && folded > 0 {
                    rows.truncate(MAIN_MODELS);
                    return (rows, folded);
                }
                (rows, 0)
            }
        }
    }

    fn is_current(&self, row: &Row) -> bool {
        self.current.0 == row.agent
            && match &self.current.1 {
                Some(model) => *model == row.model.id,
                None => row.model.default || row.model.id == "default",
            }
    }

    /// The current model's row, when it is on screen.
    fn current_index(&self, cx: &App) -> Option<usize> {
        self.rows(cx).0.iter().position(|row| self.is_current(row))
    }

    fn pick(&mut self, ix: usize, cx: &mut Context<Self>) {
        let (rows, _) = self.rows(cx);
        let Some(row) = rows.get(ix) else { return };
        cx.emit(ModelPickerEvent::Select {
            agent: row.agent.clone(),
            model: Some(row.model.id.clone()),
            effort: None,
            done: row.model.efforts.is_empty(),
        });
        // Its efforts show next, for the second half of the choice.
        self.highlighted = ix;
        self.locked = true;
        cx.notify();
    }

    fn select_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if let Tab::Agent(agent) = &tab {
            if matches!(self.models.get(agent), Some(Models::Ready(m)) if m.is_empty()) {
                self.models.remove(agent);
            }
            self.ensure_models(agent, cx);
        }
        // Favorites may come from any agent; load their names.
        if tab == Tab::Favorites {
            let agents: Vec<String> = self.favorites.iter().map(|(a, _)| a.clone()).collect();
            for agent in agents {
                self.ensure_models(&agent, cx);
            }
        }
        self.tab = tab;
        self.highlighted = 0;
        self.locked = false;
        self.show_more = false;
        cx.notify();
    }

    fn render_rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let rail_button = |id: SharedString, selected: bool, child: AnyElement| {
            div()
                .id(id)
                .relative()
                .size(px(40.))
                // Kept full size; the rail scrolls when agents don't fit.
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded_lg()
                .cursor_pointer()
                .when(selected, |this| this.bg(theme.list_active))
                .when(!selected, |this| this.hover(|this| this.bg(theme.list_hover)))
                .child(child)
                .when(selected, |this| {
                    this.child(
                        div()
                            .absolute()
                            .right(px(-8.))
                            .top(px(10.))
                            .w(px(3.))
                            .h(px(20.))
                            .rounded_full()
                            .bg(theme.primary),
                    )
                })
        };

        let divider = || div().flex_none().w(px(32.)).h(px(1.)).bg(theme.border);
        // Favorites stay on top (aligned with the search & reasoning header rule)
        // and settings at the bottom; the agents between them scroll when they don't fit.
        let mut agents = div()
            .id("model-picker-agents")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.));
        for agent in &self.agents {
            let id = agent.id.clone();
            agents = agents.child(
                rail_button(
                    format!("rail-{id}").into(),
                    self.tab == Tab::Agent(id.clone()),
                    agent_icon(&id, px(24.), cx),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_tab(Tab::Agent(id.clone()), cx)
                })),
            );
        }
        let favorites_selected = self.tab == Tab::Favorites;
        let favorites_header = div()
            .w_full()
            .mt_2()
            .mb_2()
            .h(HEADER_H)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .id("rail-favorites")
                    .relative()
                    .size(px(30.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_lg()
                    .cursor_pointer()
                    .when(favorites_selected, |this| this.bg(theme.list_active))
                    .when(!favorites_selected, |this| this.hover(|this| this.bg(theme.list_hover)))
                    .child(
                        Icon::new(IconName::Star)
                            .size(ICON)
                            .text_color(theme.foreground),
                    )
                    .when(favorites_selected, |this| {
                        this.child(
                            div()
                                .absolute()
                                .right(px(-13.))
                                .top(px(5.))
                                .w(px(3.))
                                .h(px(20.))
                                .rounded_full()
                                .bg(theme.primary),
                        )
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.select_tab(Tab::Favorites, cx))),
            );
        div()
            .id("model-picker-rail")
            .w(px(56.))
            .flex_none()
            .h_full()
            .pb_2()
            .flex()
            .flex_col()
            .items_center()
            .border_r_1()
            .border_color(theme.border)
            .child(favorites_header)
            .child(agents)
            .child(div().my_2().child(divider()))
            .child(
                Button::new("rail-agent-settings")
                    .ghost()
                    .flex_none()
                    .w(px(40.))
                    .h(px(40.))
                    .text_color(theme.muted_foreground)
                    .app_icon(IconName::Settings)
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.emit(ModelPickerEvent::OpenAgentSettings(this.machine.clone()));
                    }))
                    .app_tooltip(t("Agent settings")),
            )
    }

    fn render_row(&self, ix: usize, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let favorite = self.is_favorite(&row.agent, &row.model.id);
        let current = self.is_current(row);
        let (agent, model) = (row.agent.clone(), row.model.id.clone());
        let done = row.model.efforts.is_empty();
        div()
            .id(("model-row", ix))
            .group("model-row")
            .h(px(34.))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .rounded_lg()
            .cursor_pointer()
            .when(ix == self.highlighted, |this| this.bg(theme.list_active))
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if this.highlighted != ix && !this.locked {
                    this.highlighted = ix;
                    cx.notify();
                }
            }))
            .child(agent_icon(&row.agent, px(16.), cx))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(TEXT)
                    .child(model_display_name(&row.agent, &row.model)),
            )
            .when(current, |this| {
                this.child(Icon::new(IconName::Check).size(ICON).text_color(theme.muted_foreground))
            })
            .child(div().flex_1())
            .child(
                div()
                    .id(("favorite", ix))
                    .flex_none()
                    .size(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .when(!favorite, |this| this.invisible().group_hover("model-row", |this| this.visible()))
                    .hover(|this| this.bg(theme.list_hover))
                    .child(
                        Icon::new(IconName::Star)
                            .size(ICON)
                            .text_color(if favorite { theme.warning } else { theme.muted_foreground }),
                    )
                    .on_click(cx.listener({
                        let (agent, model) = (agent.clone(), model.clone());
                        move |_, _, _, cx| {
                            cx.stop_propagation();
                            cx.emit(ModelPickerEvent::ToggleFavorite {
                                agent: agent.clone(),
                                model: model.clone(),
                            });
                        }
                    })),
            )
            .when(ix < 9, |this| {
                this.child(
                    div()
                        .flex_none()
                        .px(px(6.))
                        .py(px(1.))
                        .rounded_md()
                        .bg(theme.secondary)
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(format!("⌘{}", ix + 1)),
                )
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.highlighted = ix;
                this.locked = true;
                cx.emit(ModelPickerEvent::Select {
                    agent: agent.clone(),
                    model: Some(model.clone()),
                    effort: None,
                    done,
                });
                cx.notify();
            }))
            .into_any_element()
    }

    /// The efforts of the highlighted model; picking one picks that model too.
    fn render_reasoning(&self, rows: &[Row], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let row = rows.get(self.highlighted).cloned();
        let header = div()
            .px_3()
            .mt_2()
            .mb_2()
            .h(HEADER_H)
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .text_size(TEXT)
            .child(div().flex_none().text_color(theme.muted_foreground).child(t("Reasoning")))
            .child(div().flex_1())
            .when_some(row.as_ref(), |this, row| {
                this.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_color(theme.muted_foreground)
                        .child(short_model_name(&model_display_name(&row.agent, &row.model))),
                )
            });
        let mut list = div().id("effort-list").flex_1().min_h_0().overflow_y_scroll().px_2().flex().flex_col().gap(px(2.));
        match row.filter(|r| !r.model.efforts.is_empty()) {
            None => {
                list = list.child(
                    div()
                        .px_3()
                        .py_2()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(t("No reasoning options for this model")),
                );
            }
            Some(row) => {
                let current = self.is_current(&row);
                let options = std::iter::once(None).chain(row.model.efforts.iter().cloned().map(Some));
                for (ix, option) in options.enumerate() {
                    let checked = current && self.effort == option;
                    let (agent, model) = (row.agent.clone(), row.model.id.clone());
                    let label = effort_label(option.as_deref());
                    list = list.child(
                        div()
                            .id(("effort", ix))
                            .h(px(34.))
                            .px_3()
                            .flex()
                            .items_center()
                            .rounded_lg()
                            .cursor_pointer()
                            .text_size(TEXT)
                            .hover(|this| this.bg(theme.list_hover))
                            .child(div().flex_1().child(label))
                            .when(checked, |this| {
                                this.child(Icon::new(IconName::Check).size(ICON).text_color(theme.muted_foreground))
                            })
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(ModelPickerEvent::Select {
                                    agent: agent.clone(),
                                    model: Some(model.clone()),
                                    effort: Some(option.clone()),
                                    done: true,
                                })
                            })),
                    );
                }
            }
        }
        div()
            .w(px(220.))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .border_l_1()
            .border_color(theme.border)
            .child(header)
            .child(list)
            .into_any_element()
    }
}

/// The height of the search box and the reasoning header, side by side.
const HEADER_H: Pixels = px(36.);

/// "Claude Opus 5.5" as "Opus 5.5", for the narrow reasoning header.
fn short_model_name(name: &str) -> String {
    name.strip_prefix("Claude ").unwrap_or(name).to_string()
}

/// How an effort reads: `None` is the model's own choice.
pub fn effort_label(effort: Option<&str>) -> String {
    match effort {
        None => t("Auto").into(),
        Some("xhigh") => t("Extra High").into(),
        Some("minimal") => t("Minimal").into(),
        Some("low") => t("Low").into(),
        Some("medium") => t("Medium").into(),
        Some("high") => t("High").into(),
        Some("max") => t("Max").into(),
        Some(other) => {
            let mut chars = other.chars();
            chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
        }
    }
}

impl ModelPicker {
    /// Models could not be listed: say why, offer to sign in or open a terminal
    /// on the agent's device to inspect/fix it, and offer to reload.
    fn render_failure(&self, agent: &str, error: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let auth_needed = needs_sign_in(error);
        let sign_in = auth_needed.then(|| self.sign_in_command(agent)).flatten();
        let name = self.agent_label(agent);
        let machine = self.machine.clone();
        let (term_label, term_primary, term_command) = match sign_in {
            Some(command) => (t("Sign in in terminal"), true, Some(command)),
            None => (t("Open in terminal"), auth_needed, None),
        };
        let mut term_button = Button::new("model-sign-in")
            .small()
            .app_icon(IconName::SquareTerminal)
            .app_label(term_label)
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(ModelPickerEvent::SignIn {
                    machine: machine.clone(),
                    command: term_command.clone(),
                });
            }));
        if term_primary {
            term_button = term_button.primary();
        } else {
            term_button = term_button.outline();
        }
        div()
            .py_6()
            .px_4()
            .flex()
            .flex_col()
            .items_center()
            .gap_3()
            .text_size(TEXT)
            .child(div().text_color(theme.muted_foreground).text_center().child(error.to_string()))
            .when(auth_needed, |this| {
                this.child(div().text_center().child(tf("Sign in to {agent} in the terminal, then reload.", &[("agent", name)])))
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(term_button)
                    .child(
                        Button::new("model-reload")
                            .outline()
                            .small()
                            .app_icon(IconName::RefreshCw)
                            .app_label(t("Reload"))
                            .on_click(cx.listener({
                                let agent = agent.to_string();
                                move |this, _, _, cx| this.reload_models(&agent, cx)
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_runner_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.runner_devices.len() <= 1 {
            return None;
        }
        let theme = cx.theme().clone();
        let active = self
            .runner_devices
            .iter()
            .find(|d| d.id == self.machine)
            .or_else(|| self.runner_devices.first());
        let (label, is_this_device, online) = match active {
            Some(d) => (d.name.clone(), d.id.is_none(), d.online),
            None => (t("This device").to_string(), true, true),
        };
        let open = self.runner_menu_open;
        let trigger = div()
            .id("runner-device-select")
            .h(px(26.))
            .min_w(px(160.))
            .max_w(px(280.))
            .px(px(8.))
            .rounded_md()
            .border_1()
            .border_color(if open { theme.ring } else { theme.border })
            .bg(theme.background)
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .text_size(TEXT)
            .hover(|this| this.bg(theme.list_hover))
            .child(Icon::new(IconName::Server).size(px(13.)).text_color(theme.muted_foreground))
            .child(
                div()
                    .w(px(6.))
                    .h(px(6.))
                    .flex_none()
                    .rounded_full()
                    .bg(if online { theme.success } else { theme.muted_foreground }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(label),
            )
            .when(is_this_device, |this| {
                this.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(t("This device")),
                )
            })
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(12.))
                    .text_color(theme.muted_foreground),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.runner_menu_open = !this.runner_menu_open;
                cx.notify();
            }));

        Some(
            div()
                .id("runner-device-bar")
                .h(px(40.))
                .flex_none()
                .px_3()
                .flex()
                .items_center()
                .border_b_1()
                .border_color(theme.border)
                .child(trigger)
                .into_any_element(),
        )
    }

    fn render_runner_dropdown(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.runner_menu_open || self.runner_devices.len() <= 1 {
            return None;
        }
        let theme = cx.theme().clone();
        let mut menu = div()
            .id("runner-device-menu")
            .w(px(260.))
            .max_h(px(260.))
            .overflow_y_scroll()
            .p_1()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_md()
            .flex()
            .flex_col()
            .gap(px(2.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        for (ix, device) in self.runner_devices.iter().enumerate() {
            let selected = self.machine == device.id;
            let online = device.online;
            let id = device.id.clone();
            let badge = if device.id.is_none() {
                Some(t("This device"))
            } else if !online {
                Some(t("Offline"))
            } else {
                None
            };
            let mut row = div()
                .id(("runner-device-option", ix))
                .h(px(30.))
                .px_2()
                .rounded_md()
                .flex()
                .items_center()
                .gap(px(8.))
                .text_size(TEXT)
                .when(selected, |this| this.bg(theme.list_active))
                .when(online, |this| {
                    this.cursor_pointer()
                        .text_color(theme.foreground)
                        .hover(|this| this.bg(theme.list_hover))
                })
                .when(!online, |this| {
                    this.text_color(theme.muted_foreground).opacity(0.5)
                })
                .child(
                    div()
                        .w(px(6.))
                        .h(px(6.))
                        .flex_none()
                        .rounded_full()
                        .bg(if online { theme.success } else { theme.muted_foreground }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .child(device.name.clone()),
                )
                .when_some(badge, |this, text| {
                    this.child(
                        div()
                            .flex_none()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded_sm()
                            .bg(theme.muted)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(text),
                    )
                })
                .when(selected, |this| {
                    this.child(
                        Icon::new(IconName::Check)
                            .size(px(12.))
                            .flex_none()
                            .text_color(theme.foreground),
                    )
                });
            if online {
                row = row.on_click(cx.listener(move |this, _, _, cx| {
                    this.runner_menu_open = false;
                    if this.machine != id {
                        cx.emit(ModelPickerEvent::SelectRunnerDevice(id.clone()));
                    } else {
                        cx.notify();
                    }
                }));
            }
            menu = menu.child(row);
        }

        // Transparent backdrop within ModelPicker so clicking outside the menu
        // closes only the device dropdown without dismissing ModelPicker.
        Some(
            div()
                .id("runner-device-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.runner_menu_open = false;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(38.))
                        .left(px(12.))
                        .child(menu),
                )
                .into_any_element(),
        )
    }
}

impl Render for ModelPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (rows, folded) = self.rows(cx);
        let reasoning = self.render_reasoning(&rows, cx);
        let runner_bar = self.render_runner_bar(cx);
        let runner_dropdown = self.render_runner_dropdown(cx);
        let searching = !self.query.read(cx).value().trim().is_empty();
        let loading = if self.agents_loading {
            Some(None)
        } else {
            match &self.tab {
                Tab::Agent(agent) if !agent.is_empty() => match self.models.get(agent) {
                    Some(Models::Loading) | None => Some(None),
                    Some(Models::Failed(err)) => Some(Some(err.clone())),
                    Some(Models::Ready(_)) => None,
                },
                _ => None,
            }
        };

        let empty = |text: String| {
            div()
                .py_8()
                .flex()
                .justify_center()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(text)
        };

        let mut list = div()
            .id("model-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2()
            .pb_2()
            .flex()
            .flex_col()
            .gap(px(2.));
        if rows.is_empty() {
            list = list.child(match (&loading, searching, &self.tab) {
                (Some(None), false, _) => div()
                    .py_8()
                    .flex()
                    .justify_center()
                    .child(Spinner::new().small())
                    .into_any_element(),
                (Some(Some(err)), false, Tab::Agent(agent)) => self.render_failure(agent, err, cx),
                (Some(Some(err)), false, _) => empty(err.clone()).into_any_element(),
                (_, true, _) => empty(t("No matching models").into()).into_any_element(),
                (_, false, Tab::Favorites) => {
                    empty(t("Star a model to keep it here").into()).into_any_element()
                }
                (_, false, Tab::Agent(agent)) => {
                    let agent = agent.clone();
                    div()
                        .py_8()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(TEXT)
                                .text_color(theme.muted_foreground)
                                .child(t("This agent lists no models")),
                        )
                        .child(
                            Button::new("retry-empty-models")
                                .outline()
                                .small()
                                .app_icon(IconName::RefreshCw)
                                .app_label(t("Try again"))
                                .on_click(cx.listener(move |this, _, _, cx| this.reload_models(&agent, cx))),
                        )
                        .into_any_element()
                }
            });
        }
        for (ix, row) in rows.iter().enumerate() {
            list = list.child(self.render_row(ix, row, cx));
        }
        if folded > 0 {
            list = list.child(
                div()
                    .id("more-models")
                    .px_3()
                    .py(px(7.))
                    .flex()
                    .items_center()
                    .rounded_lg()
                    .cursor_pointer()
                    .hover(|this| this.bg(theme.list_hover))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(div().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(t("More models")))
                            .child(
                                div()
                                    .text_size(TEXT)
                                    .text_color(theme.muted_foreground)
                                    .child(tf("{n} models", &[("n", folded.to_string())])),
                            ),
                    )
                    .child(Icon::new(IconName::ChevronRight).size(ICON).text_color(theme.muted_foreground))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_more = true;
                        cx.notify();
                    })),
            );
        }

        div()
            .key_context("ModelPicker")
            .on_action(cx.listener(|this, _: &Pick1, _, cx| this.pick(0, cx)))
            .on_action(cx.listener(|this, _: &Pick2, _, cx| this.pick(1, cx)))
            .on_action(cx.listener(|this, _: &Pick3, _, cx| this.pick(2, cx)))
            .on_action(cx.listener(|this, _: &Pick4, _, cx| this.pick(3, cx)))
            .on_action(cx.listener(|this, _: &Pick5, _, cx| this.pick(4, cx)))
            .on_action(cx.listener(|this, _: &Pick6, _, cx| this.pick(5, cx)))
            .on_action(cx.listener(|this, _: &Pick7, _, cx| this.pick(6, cx)))
            .on_action(cx.listener(|this, _: &Pick8, _, cx| this.pick(7, cx)))
            .on_action(cx.listener(|this, _: &Pick9, _, cx| this.pick(8, cx)))
            .relative()
            .w(px(700.))
            .h(if runner_bar.is_some() { px(440.) } else { px(400.) })
            .flex()
            .flex_col()
            .when_some(runner_bar, |this, bar| this.child(bar))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(self.render_rail(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                // The same height and rule across rail, search, and
                                // reasoning headers, so all three read as one line.
                                div()
                                    .px_3()
                                    .mt_2()
                                    .mb_2()
                                    .h(HEADER_H)
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .border_b_1()
                                    .border_color(theme.border)
                                    .text_size(TEXT)
                                    .child(
                                        Input::new(&self.query).text_size(TEXT)
                                            .appearance(false)
                                            .prefix(
                                                Icon::new(IconName::Search)
                                                    .size(ICON)
                                                    .text_color(theme.muted_foreground),
                                            ),
                                    ),
                            )
                            .child(list),
                    )
                    .child(reasoning),
            )
            .when_some(runner_dropdown, |this, menu| this.child(menu))
    }
}

#[cfg(test)]
mod sign_in_tests {
    use super::needs_sign_in;

    #[test]
    fn spots_a_missing_sign_in() {
        assert!(needs_sign_in("acp session/new: Authentication required"));
        assert!(needs_sign_in("Not logged in · Please run /login"));
        assert!(needs_sign_in(
            "acp session/new: Authentication required. Not logged in. Set the KIRO_API_KEY environment variable or run `kiro-cli login` first."
        ));
        assert!(!needs_sign_in("agent `x` is not installed"));
    }
}
