//! Make or edit a bot and start or edit a group chat of bots.

use std::path::PathBuf;

use crate::style::AppButtonStyle as _;

use agl::protocol::AgentInfo;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    menu::DropdownMenu as _,
    popover::Popover,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agl_bridge::ModelInfo;
use crate::bot_avatars::{self, AvatarShape, AvatarStyle, ThemeColor};
use crate::bots::{self, Bot, GROUP_MAX, GROUP_MIN};
use crate::desktop_core::BotProfile;
use crate::i18n::{t, tf};
use crate::model_picker::{ModelPicker, ModelPickerEvent};
use crate::project_dialog::{FolderPicker, FolderPickerEvent};
use crate::style::layout;
use crate::style::size::{ICON, TEXT};

pub const WIDTH: f32 = 520.;
pub const BOT_WIDTH: f32 = 440.;

pub enum BotDialogEvent {
    Save(BotProfile),
    ToggleFavorite { agent: String, model: String },
    OpenAgentSettings(Option<String>),
    SignIn { machine: Option<String>, command: Option<String> },
    Cancel,
}

pub struct BotDialog {
    bot_id: Option<String>,
    machine: Option<String>,
    shape: Option<&'static AvatarShape>,
    color: &'static ThemeColor,
    legacy_avatar: Option<String>,
    description: String,
    agent: String,
    model: Option<String>,
    effort: Option<String>,
    agents: Vec<AgentInfo>,
    agent_notice: Option<String>,
    composer_default: (Option<String>, Option<String>, Option<String>),
    picker: Entity<ModelPicker>,
    picker_open: bool,
    name: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

fn select_initial_agent(
    agent: &mut String,
    model: &mut Option<String>,
    effort: &mut Option<String>,
    agents: &[AgentInfo],
    default: &(Option<String>, Option<String>, Option<String>),
) {
    if !agent.is_empty() {
        return;
    }
    if let Some(preferred) = &default.0
        && agents.iter().any(|info| &info.id == preferred)
    {
        agent.clone_from(preferred);
        model.clone_from(&default.1);
        effort.clone_from(&default.2);
    } else if let Some(first) = agents.first() {
        agent.clone_from(&first.id);
    }
}

/// Format an agent and model name together without repeating the agent name
/// when the model display name already begins with it (e.g. "Claude Opus 4.6").
pub(crate) fn format_agent_model(agent_name: &str, model_name: &str) -> String {
    if model_name.is_empty() || model_name.eq_ignore_ascii_case(agent_name) {
        return agent_name.to_string();
    }
    if model_name.to_lowercase().starts_with(&format!("{} ", agent_name.to_lowercase())) {
        return model_name.to_string();
    }
    format!("{agent_name} · {model_name}")
}

#[cfg(test)]
mod tests {
    use super::{AgentInfo, format_agent_model, select_initial_agent};

    #[test]
    fn delayed_agent_detection_initializes_a_new_bot_once() {
        let agent = |id| -> AgentInfo {
            serde_json::from_value(serde_json::json!({ "id": id, "available": true })).unwrap()
        };
        let agents = [agent("codex"), agent("claude")];
        let default = (Some("claude".into()), Some("opus".into()), Some("high".into()));
        let (mut chosen, mut model, mut effort) = (String::new(), None, None);
        select_initial_agent(&mut chosen, &mut model, &mut effort, &[], &default);
        assert!(chosen.is_empty());
        select_initial_agent(&mut chosen, &mut model, &mut effort, &agents, &default);
        assert_eq!((&*chosen, model.as_deref(), effort.as_deref()), ("claude", Some("opus"), Some("high")));

        chosen = "codex".into();
        model = Some("my-choice".into());
        select_initial_agent(&mut chosen, &mut model, &mut effort, &agents, &default);
        assert_eq!((&*chosen, model.as_deref()), ("codex", Some("my-choice")));
    }

    #[test]
    fn formats_agent_and_model_without_duplicating_prefix() {
        assert_eq!(format_agent_model("Claude", "Claude Opus 4.6"), "Claude Opus 4.6");
        assert_eq!(format_agent_model("Codex", "GPT-5.4"), "Codex · GPT-5.4");
        assert_eq!(format_agent_model("Claude", "Claude"), "Claude");
    }
}

impl EventEmitter<BotDialogEvent> for BotDialog {}

impl BotDialog {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        bot: Option<Bot>,
        machine: Option<String>,
        agents: Option<Result<Vec<AgentInfo>, String>>,
        favorites: Vec<(String, String)>,
        default: (Option<String>, Option<String>, Option<String>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (bot_id, shape, color, legacy_avatar, name, description, agent, model, effort) = match bot {
            Some(bot) => match bot_avatars::parse(&bot.avatar) {
                Some((shape, color)) => (
                    Some(bot.id),
                    Some(shape),
                    color,
                    None,
                    bot.name,
                    bot.description,
                    bot.agent,
                    bot.model,
                    bot.effort,
                ),
                None => (
                    Some(bot.id),
                    None,
                    bot_avatars::default_color(),
                    Some(bot.avatar),
                    bot.name,
                    bot.description,
                    bot.agent,
                    bot.model,
                    bot.effort,
                ),
            },
            None => {
                let (shape, color) = bot_avatars::pick_default(crate::threads::now_secs() as usize);
                (None, Some(shape), color, None, String::new(), String::new(), String::new(), None, None)
            }
        };
        let name = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(t("Name your Bot"));
            input.set_value(name, window, cx);
            input
        });
        let picker = cx.new(|cx| {
            let mut picker = ModelPicker::new(window, cx);
            picker.set_machine(machine.clone(), cx);
            picker
        });
        let mut had_name = !name.read(cx).value().trim().is_empty();
        let _subscriptions = vec![
            cx.subscribe(&name, move |this: &mut Self, input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let has_name = !input.read(cx).value().trim().is_empty();
                    if has_name != had_name {
                        had_name = has_name;
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } => this.submit(cx),
                _ => {}
            }),
            cx.subscribe(&picker, Self::on_picker),
            cx.observe(&picker, {
                let mut last_rev = 0u64;
                move |_, picker, cx| {
                    let rev = picker.read(cx).models_rev();
                    if rev != last_rev {
                        last_rev = rev;
                        cx.notify();
                    }
                }
            }),
        ];
        let mut dialog = Self {
            bot_id,
            machine,
            shape,
            color,
            legacy_avatar,
            description,
            agent,
            model,
            effort,
            agents: Vec::new(),
            agent_notice: None,
            composer_default: default,
            picker,
            picker_open: false,
            name,
            _subscriptions,
        };
        dialog.set_agents(agents, favorites, cx);
        dialog
    }

    pub fn machine(&self) -> Option<&str> {
        self.machine.as_deref()
    }

    pub fn selected_agent(&self) -> &str {
        &self.agent
    }

    fn on_picker(&mut self, _: Entity<ModelPicker>, event: &ModelPickerEvent, cx: &mut Context<Self>) {
        match event {
            ModelPickerEvent::Select { agent, model, effort, done } => {
                if *agent != self.agent {
                    self.effort = None;
                }
                self.agent = agent.clone();
                self.model = model.clone().filter(|m| m != "default");
                if let Some(effort) = effort {
                    self.effort = effort.clone();
                }
                if *done {
                    self.picker_open = false;
                }
            }
            ModelPickerEvent::ToggleFavorite { agent, model } => {
                cx.emit(BotDialogEvent::ToggleFavorite { agent: agent.clone(), model: model.clone() });
            }
            ModelPickerEvent::OpenAgentSettings(machine) => {
                self.picker_open = false;
                cx.emit(BotDialogEvent::OpenAgentSettings(machine.clone()));
            }
            ModelPickerEvent::SignIn { machine, command } => {
                self.picker_open = false;
                cx.emit(BotDialogEvent::SignIn {
                    machine: machine.clone(),
                    command: command.clone(),
                });
            }
            ModelPickerEvent::SelectRunnerDevice(_) => {}
        }
        cx.notify();
    }

    pub fn set_agents(
        &mut self,
        result: Option<Result<Vec<AgentInfo>, String>>,
        favorites: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        (self.agents, self.agent_notice) = match result {
            Some(Ok(agents)) => (agents, None),
            Some(Err(err)) => (Vec::new(), Some(err)),
            None => (Vec::new(), Some(t("Detecting agents…").to_owned())),
        };
        select_initial_agent(
            &mut self.agent,
            &mut self.model,
            &mut self.effort,
            &self.agents,
            &self.composer_default,
        );
        self.picker.update(cx, |picker, cx| {
            picker.set_agents(&self.agents, cx);
            if !self.agent.is_empty() {
                picker.ensure_models(&self.agent, cx);
            }
        });
        self.set_favorites(favorites, cx);
        cx.notify();
    }

    pub fn set_favorites(&mut self, mut favorites: Vec<(String, String)>, cx: &mut Context<Self>) {
        favorites.retain(|(agent, _)| self.agents.iter().any(|info| info.id == *agent));
        self.picker.update(cx, |picker, cx| picker.set_favorites(favorites, cx));
    }

    fn set_picker_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_open = open;
        if open {
            let agent = if !self.agent.is_empty() && self.agents.iter().any(|a| a.id == self.agent) {
                self.agent.clone()
            } else if let Some(first) = self.agents.first() {
                first.id.clone()
            } else {
                self.picker_open = false;
                cx.notify();
                return;
            };
            let (model, effort) = if agent == self.agent {
                (self.model.clone(), self.effort.clone())
            } else {
                (None, None)
            };
            self.picker.update(cx, |picker, cx| picker.open(agent, model, effort, window, cx));
        }
        cx.notify();
    }

    fn current_model(&self, cx: &App) -> Option<ModelInfo> {
        let models = self.picker.read(cx).models(&self.agent).unwrap_or_default();
        match &self.model {
            Some(id) => models.iter().find(|m| &m.id == id),
            None => models.iter().find(|m| m.default).or_else(|| models.first()),
        }
        .cloned()
    }

    fn render_model_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if self.agents.is_empty() {
            let notice = self.agent_notice.clone().unwrap_or_else(|| t("No agent enabled").into());
            let clickable = self.agent_notice.is_none();
            return div()
                .id("bot-model-empty")
                .h(px(38.))
                .px(layout::SPACE_3)
                .flex()
                .items_center()
                .gap(layout::SPACE_2)
                .rounded(px(10.))
                .border_1()
                .border_color(theme.input)
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(Icon::new(IconName::Bot).size(ICON).flex_none())
                .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(notice))
                .when(clickable, |this| {
                    this.cursor_pointer()
                        .hover(|this| this.bg(theme.list_hover))
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.emit(BotDialogEvent::OpenAgentSettings(this.machine.clone()));
                        }))
                })
                .into_any_element();
        }
        let installed = self.agents.iter().any(|a| a.id == self.agent);
        let agent_name = self
            .agents
            .iter()
            .find(|a| a.id == self.agent)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| crate::threads::agent_name(&self.agent));
        let model = self.current_model(cx);
        let label = if !installed && !self.agent.is_empty() {
            format!("{agent_name} · {}", t("Not installed"))
        } else {
            let model_name = match (&model, &self.model) {
                (Some(info), _) => crate::model_picker::model_display_name(&self.agent, info),
                (None, Some(id)) => id.clone(),
                (None, None) => t("Default").to_string(),
            };
            format_agent_model(&agent_name, &model_name)
        };
        let effort = installed
            .then_some(model)
            .flatten()
            .filter(|m| !m.efforts.is_empty())
            .map(|_| crate::model_picker::effort_label(self.effort.as_deref()));
        let picker = self.picker.clone();
        Popover::new("bot-model-picker")
            .anchor(Anchor::BottomLeft)
            .open(self.picker_open)
            .on_open_change(cx.listener(|this, open: &bool, window, cx| this.set_picker_open(*open, window, cx)))
            .p_0()
            .trigger(
                Button::new("bot-model")
                    .outline()
                    .w_full()
                    .h(px(38.))
                    .px(layout::SPACE_3)
                    .rounded(px(10.))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_2)
                            .text_size(TEXT)
                            .child(crate::agent_icons::agent_icon(&self.agent, crate::style::size::icon_pixels(cx), cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_left()
                                    .child(label),
                            )
                            .when_some(effort, |this, effort| {
                                this.child(div().flex_none().text_color(theme.muted_foreground).child(effort))
                            })
                            .child(Icon::new(IconName::ChevronDown).size(ICON).flex_none().text_color(theme.muted_foreground)),
                    ),
            )
            .content(move |_, _, _| picker.clone())
            .into_any_element()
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
                instructions: None,
                agent: (!self.agent.is_empty()).then(|| self.agent.clone()),
                model: self.model.clone(),
                effort: self.effort.clone(),
                access: None,
            }));
        }
    }
}

/// A labelled row of a dialog.
fn field(label: &'static str, content: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(layout::SPACE_1)
        .child(div().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(t(label)))
        .child(content)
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
            .child(div().mt(px(18.)).child(field("Agent and model", self.render_model_picker(cx))))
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
    /// Every bot to pick from.
    bots: Vec<Bot>,
    picked: Vec<String>,
    /// Designated lead/coordinator bot id (AGC handles per-turn routing automatically).
    lead_bot: Option<String>,
    /// The device the workspace lives on (`None`: this device).
    machine: Option<String>,
    /// Existing projects in the active workspace, offered for quick binding.
    projects: Vec<PathBuf>,
    /// The folder its bots share; `None`: the group chat's own workspace.
    folder: Option<PathBuf>,
    /// Remote folder picker dialog while it is open.
    picker: Option<(Entity<FolderPicker>, Subscription)>,
    _subscription: Subscription,
}

impl EventEmitter<GroupDialogEvent> for GroupDialog {}

impl GroupDialog {
    /// A dialog for a new group, or editing `group`.
    pub fn new(
        bots: Vec<Bot>,
        group: Option<bots::Group>,
        machine: Option<String>,
        projects: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editing = group.is_some();
        let group = group.unwrap_or_else(|| bots::Group::new(String::new(), Vec::new(), None));
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(t("Named after its bots, unless you name it"));
            input.set_value(group.name.clone(), window, cx);
            input
        });
        let picked = group.bots.clone();
        let lead_bot = group.lead_bot.clone().or_else(|| picked.first().cloned());
        let folder = group.folder.clone();
        let _subscription = cx.subscribe(&input, |this: &mut Self, _, event: &InputEvent, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.submit(cx);
            }
        });
        Self {
            group,
            editing,
            title: input,
            bots,
            picked,
            lead_bot,
            machine,
            projects,
            folder,
            picker: None,
            _subscription,
        }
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
        group.bots = self.picked.clone();
        group.folder = self.folder.clone();
        group.routing_mode = bots::RoutingMode::Auto;
        group.dispatch_order = bots::DispatchOrder::Auto;
        group.lead_bot = self
            .lead_bot
            .clone()
            .filter(|id| self.picked.contains(id))
            .or_else(|| self.picked.first().cloned());
        cx.emit(GroupDialogEvent::Save(group));
    }

    fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(machine) = self.machine.clone() {
            let picker = cx.new(|cx| FolderPicker::new(machine, window, cx));
            let subscription = cx.subscribe_in(&picker, window, |this, _, event: &FolderPickerEvent, window, cx| {
                window.close_dialog(cx);
                this.picker = None;
                if let FolderPickerEvent::Pick(dir) = event {
                    this.folder = Some(dir.clone());
                }
                cx.notify();
            });
            self.picker = Some((picker.clone(), subscription));
            window.open_dialog(cx, move |dialog, _, _| {
                dialog
                    .w(px(crate::project_dialog::WIDTH))
                    .centered()
                    .title(t("Shared folder"))
                    .on_ok(|_, _, _| false)
                    .child(picker.clone())
            });
            return;
        }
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
                this.folder = Some(path);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn render_folder_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let current = self.folder.clone();
        let dialog = cx.entity().downgrade();
        let projects = self.projects.clone();
        let selected = current.clone();

        let (icon, label_text, is_default) = match &current {
            Some(dir) => (IconName::Folder, crate::threads::project_label(dir), false),
            None => (IconName::FolderRoot, t("The group chat's own folder").to_string(), true),
        };

        let trigger = Button::new("group-folder-select")
            .outline()
            .w_full()
            .h(layout::CONTROL)
            .px(layout::SPACE_2)
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .text_size(TEXT)
                    .child(Icon::new(icon).size(ICON).flex_none().text_color(theme.muted_foreground))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_left()
                            .text_color(if is_default { theme.muted_foreground } else { theme.foreground })
                            .child(label_text),
                    )
                    .child(Icon::new(IconName::ChevronDown).size(ICON).flex_none().text_color(theme.muted_foreground)),
            )
            .dropdown_menu(move |mut menu, _, _| {
                let reset = dialog.clone();
                menu = menu.item(
                    crate::style::menu_item_with_icon(t("The group chat's own folder"), IconName::FolderRoot)
                        .checked(selected.is_none())
                        .on_click(move |_, _, cx| {
                            let _ = reset.update(cx, |this, cx| {
                                this.folder = None;
                                cx.notify();
                            });
                        }),
                );
                if !projects.is_empty() {
                    menu = menu.separator();
                    for project in &projects {
                        let pick = dialog.clone();
                        let path = project.clone();
                        let is_selected = selected.as_ref() == Some(project);
                        menu = menu.item(
                            crate::style::menu_item_with_icon(crate::threads::project_label(project), IconName::Folder)
                                .checked(is_selected)
                                .on_click(move |_, _, cx| {
                                    let _ = pick.update(cx, |this, cx| {
                                        this.folder = Some(path.clone());
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                }
                menu = menu.separator();
                let browse = dialog.clone();
                menu.item(
                    crate::style::menu_item_with_icon(t("Choose folder…"), IconName::FolderPlus).on_click(
                        move |_, window, cx| {
                            let _ = browse.update(cx, |this, cx| this.choose_folder(window, cx));
                        },
                    ),
                )
            });

        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(layout::SPACE_1)
            .child(div().w_full().min_w_0().overflow_hidden().child(trigger))
            .when_some(current, |this, dir| {
                this.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .text_size(rems(0.82))
                        .text_color(theme.muted_foreground)
                        .child(dir.display().to_string()),
                )
            })
            .child(
                div()
                    .text_size(rems(0.84))
                    .text_color(theme.muted_foreground)
                    .child(t("Every bot in the group works here, so each can use what the others made.")),
            )
            .into_any_element()
    }

    fn toggle(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(ix) = self.picked.iter().position(|p| p == id) {
            self.picked.remove(ix);
            if self.lead_bot.as_deref() == Some(id) {
                self.lead_bot = self.picked.first().cloned();
            }
        } else if self.picked.len() < GROUP_MAX {
            self.picked.push(id.to_string());
            if self.lead_bot.is_none() {
                self.lead_bot = Some(id.to_string());
            }
        }
        cx.notify();
    }

    fn set_lead(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.picked.iter().any(|p| p == id) {
            self.lead_bot = Some(id.to_string());
            cx.notify();
        }
    }
}

impl Render for GroupDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let full = self.picked.len() >= GROUP_MAX;
        let too_few = self.bots.len() < GROUP_MIN;
        let list = div()
            .id("group-bots")
            .max_h(px(260.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(self.bots.iter().map(|bot| {
                let picked = self.picked.contains(&bot.id);
                let is_lead = picked
                    && self.lead_bot.as_deref().or(self.picked.first().map(String::as_str)) == Some(bot.id.as_str());
                let show_lead_btn = picked;
                let id = bot.id.clone();
                let lead_id = bot.id.clone();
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
                    .when(show_lead_btn, |this| {
                        this.child(
                            div()
                                .id(SharedString::from(format!("group-lead-{}", bot.id)))
                                .px(px(8.))
                                .py(px(2.))
                                .rounded_full()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .border_1()
                                .border_color(if is_lead { theme.primary } else { theme.border })
                                .when(is_lead, |el| el.bg(theme.primary).text_color(theme.primary_foreground))
                                .when(!is_lead, |el| el.text_color(theme.muted_foreground))
                                .cursor_pointer()
                                .child(if is_lead { t("Lead") } else { t("Set lead") })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.set_lead(&lead_id, cx);
                                })),
                        )
                    })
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
            .child(field("Group name", Input::new(&self.title).text_size(TEXT)))
            .child(field("Shared folder", self.render_folder_picker(cx)))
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
