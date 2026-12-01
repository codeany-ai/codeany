//! Make or edit a bot (its face, name, instructions and the agent it runs
//! on), and start or edit a group chat of bots.

use crate::style::AppButtonStyle as _;

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use agl::protocol::AgentInfo;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    menu::DropdownMenu as _,
    popover::Popover,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agl_bridge::ModelInfo;
use crate::model_picker::{ModelPicker, ModelPickerEvent};
use crate::bots::{self, Bot, GROUP_MAX, GROUP_MIN};
use crate::i18n::{t, tf};
use crate::style::layout;
use crate::style::size::{ICON, TEXT};
use crate::threads::{ACCESS_LEVELS, access_name};

pub const WIDTH: f32 = 520.;

pub enum BotDialogEvent {
    /// When memory was edited, compare the original with the service before saving.
    Save(Bot, Option<(String, String)>),
    /// Star or unstar a model in the picker, for every picker.
    ToggleFavorite { agent: String, model: String },
    /// Open Settings → Agents, from the picker.
    OpenAgentSettings,
    /// Sign in to an agent, by its command run in a terminal.
    SignIn(String),
    Cancel,
}

pub struct BotDialog {
    /// The bot as it was, when editing one; a new one otherwise.
    bot: Bot,
    editing: bool,
    name: Entity<InputState>,
    description: Entity<InputState>,
    instructions: Entity<TextareaState>,
    /// What it remembers, while editing a bot.
    memory: Option<(String, Entity<TextareaState>)>,
    /// The agents to run it on.
    agents: Vec<AgentInfo>,
    agent_notice: Option<String>,
    composer_default: (Option<String>, Option<String>, Option<String>),
    /// Its agent, model and effort, picked as a conversation's are.
    picker: Entity<ModelPicker>,
    picker_open: bool,
    _subscriptions: Vec<Subscription>,
}

fn select_initial_agent(
    bot: &mut Bot,
    agents: &[AgentInfo],
    default: &(Option<String>, Option<String>, Option<String>),
) {
    if !bot.agent.is_empty() {
        return;
    }
    if let Some(preferred) = &default.0
        && agents.iter().any(|info| &info.id == preferred)
    {
        bot.agent.clone_from(preferred);
        bot.model.clone_from(&default.1);
        bot.effort.clone_from(&default.2);
    } else if let Some(first) = agents.first() {
        bot.agent.clone_from(&first.id);
    }
}

#[cfg(test)]
mod tests {
    use super::{AgentInfo, Bot, select_initial_agent};

    #[test]
    fn delayed_agent_detection_initializes_a_new_bot_once() {
        let agent = |id| -> AgentInfo {
            serde_json::from_value(serde_json::json!({ "id": id, "available": true })).unwrap()
        };
        let agents = [agent("codex"), agent("claude")];
        let default = (Some("claude".into()), Some("opus".into()), Some("high".into()));
        let mut bot = Bot::new("Reviewer".into(), String::new(), String::new(), "ask".into());
        select_initial_agent(&mut bot, &[], &default);
        assert!(bot.agent.is_empty());
        select_initial_agent(&mut bot, &agents, &default);
        assert_eq!((&*bot.agent, bot.model.as_deref(), bot.effort.as_deref()), ("claude", Some("opus"), Some("high")));

        bot.agent = "codex".into();
        bot.model = Some("my-choice".into());
        select_initial_agent(&mut bot, &agents, &default);
        assert_eq!((&*bot.agent, bot.model.as_deref()), ("codex", Some("my-choice")));

        let mut bot = Bot::new("Reviewer".into(), String::new(), String::new(), "ask".into());
        select_initial_agent(&mut bot, &agents[..1], &default);
        assert_eq!((&*bot.agent, bot.model, bot.effort), ("codex", None, None));
    }
}

impl EventEmitter<BotDialogEvent> for BotDialog {}

impl BotDialog {
    /// A dialog editing `bot`, or making a new one when `None`, on one of
    /// `agents`: the composer's agent, model and effort (`default`) when it
    /// is one of them, else the first. `favorites`: the models starred.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        bot: Option<Bot>,
        agents: Option<Result<Vec<AgentInfo>, String>>,
        favorites: Vec<(String, String)>,
        default: (Option<String>, Option<String>, Option<String>),
        default_access: String,
        memory: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editing = bot.is_some();
        let memory = memory.map(|text| {
            let editor = cx.new(|cx| {
                let mut input = TextareaState::new(window, cx)
                    .auto_grow(3, 8)
                    .placeholder(t("Nothing yet: it notes here what to keep from one conversation to the next."));
                input.set_value(text.clone(), window, cx);
                input
            });
            (text, editor)
        });
        let bot = bot.unwrap_or_else(|| {
            let avatar = bots::AVATARS[(crate::threads::now_secs() as usize) % bots::AVATARS.len()];
            Bot::new(String::new(), avatar.into(), String::new(), default_access)
        });
        let picker = cx.new(|cx| ModelPicker::new(window, cx));
        let input = |value: &str, placeholder: &str, window: &mut Window, cx: &mut Context<Self>| {
            let placeholder = SharedString::from(placeholder.to_string());
            let value = value.to_string();
            cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder(placeholder);
                input.set_value(value, window, cx);
                input
            })
        };
        let name = input(&bot.name, t("e.g. Code Reviewer"), window, cx);
        let description = input(&bot.description, t("What it is for, in one line"), window, cx);
        let instructions = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx)
                .auto_grow(5, 12)
                .placeholder(t("Its role, what it knows, how it answers…"));
            input.set_value(bot.instructions.clone(), window, cx);
            input
        });
        let _subscriptions = vec![
            cx.subscribe(&name, |this: &mut Self, _, event: &InputEvent, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => this.submit(cx),
                _ => {}
            }),
            cx.subscribe(&picker, Self::on_picker),
            // Model names and efforts arrive as the picker loads them.
            cx.observe(&picker, |_, _, cx| cx.notify()),
        ];
        let mut dialog = Self {
            bot, editing, name, description, instructions, memory,
            agents: Vec::new(), agent_notice: None, composer_default: default, picker,
            picker_open: false, _subscriptions,
        };
        dialog.set_agents(agents, favorites, cx);
        dialog
    }

    fn on_picker(&mut self, _: Entity<ModelPicker>, event: &ModelPickerEvent, cx: &mut Context<Self>) {
        match event {
            ModelPickerEvent::Select { agent, model, effort, done } => {
                if *agent != self.bot.agent {
                    // Efforts belong to a model family.
                    self.bot.effort = None;
                }
                self.bot.agent = agent.clone();
                self.bot.model = model.clone().filter(|m| m != "default");
                if let Some(effort) = effort {
                    self.bot.effort = effort.clone();
                }
                if *done {
                    self.picker_open = false;
                }
            }
            ModelPickerEvent::ToggleFavorite { agent, model } => {
                cx.emit(BotDialogEvent::ToggleFavorite { agent: agent.clone(), model: model.clone() });
            }
            ModelPickerEvent::OpenAgentSettings => cx.emit(BotDialogEvent::OpenAgentSettings),
            ModelPickerEvent::SignIn { command } => cx.emit(BotDialogEvent::SignIn(command.clone())),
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
        if !self.editing {
            select_initial_agent(&mut self.bot, &self.agents, &self.composer_default);
        }
        self.picker.update(cx, |picker, cx| {
            picker.set_agents(&self.agents, cx);
            if !self.bot.agent.is_empty() {
                picker.ensure_models(&self.bot.agent, cx);
            }
        });
        self.set_favorites(favorites, cx);
        cx.notify();
    }

    /// The models starred, as they change.
    pub fn set_favorites(&mut self, mut favorites: Vec<(String, String)>, cx: &mut Context<Self>) {
        favorites.retain(|(agent, _)| self.agents.iter().any(|info| info.id == *agent));
        self.picker.update(cx, |picker, cx| picker.set_favorites(favorites, cx));
    }

    fn set_picker_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_open = open;
        if open {
            let (agent, model, effort) = (self.bot.agent.clone(), self.bot.model.clone(), self.bot.effort.clone());
            self.picker.update(cx, |picker, cx| picker.open(agent, model, effort, window, cx));
        }
        cx.notify();
    }

    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.name.update(cx, |input, cx| input.focus(window, cx));
    }

    fn ready(&self, cx: &App) -> bool {
        !self.name.read(cx).value().trim().is_empty() && !self.bot.agent.is_empty()
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if !self.ready(cx) {
            return;
        }
        let mut bot = self.bot.clone();
        // "@" starts a mention: a name is the part after it.
        bot.name = self.name.read(cx).value().trim().trim_start_matches('@').chars().take(40).collect();
        bot.description = self.description.read(cx).value().trim().to_string();
        bot.instructions = self.instructions.read(cx).value().trim().to_string();
        let memory = self.memory.as_ref().and_then(|(original, editor)| {
            let edited = editor.read(cx).value();
            (edited.as_ref() != original.as_str()).then(|| (original.clone(), edited.to_string()))
        });
        cx.emit(BotDialogEvent::Save(bot, memory));
    }

    fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
                this.bot.folder = Some(path);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Its model as the picker names it: the one picked, else the agent's default.
    fn model(&self, cx: &App) -> Option<ModelInfo> {
        let models = self.picker.read(cx).models(&self.bot.agent).unwrap_or_default();
        match &self.bot.model {
            Some(id) => models.iter().find(|m| &m.id == id),
            None => models.iter().find(|m| m.default).or_else(|| models.first()),
        }
        .cloned()
    }

    /// "Codex · GPT-5 · Medium": its agent, model and (where the model
    /// offers a choice) effort, as the composer shows them.
    fn render_model_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if self.agents.is_empty() {
            let notice = self.agent_notice.clone().unwrap_or_else(|| t("No agent enabled").into());
            return div().text_size(TEXT).text_color(theme.muted_foreground).child(notice).into_any_element();
        }
        let agent_name = self
            .agents
            .iter()
            .find(|a| a.id == self.bot.agent)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| crate::threads::agent_name(&self.bot.agent));
        let model = self.model(cx);
        let model_name = match (&model, &self.bot.model) {
            (Some(info), _) => crate::model_picker::model_display_name(&self.bot.agent, info),
            (None, Some(id)) => id.clone(),
            (None, None) => t("Default").to_string(),
        };
        let effort = model
            .filter(|m| !m.efforts.is_empty())
            .map(|_| crate::model_picker::effort_label(self.bot.effort.as_deref()));
        let picker = self.picker.clone();
        Popover::new("bot-model-picker")
            .anchor(Anchor::TopLeft)
            .open(self.picker_open)
            .on_open_change(cx.listener(|this, open: &bool, window, cx| this.set_picker_open(*open, window, cx)))
            .p_0()
            .trigger(
                Button::new("bot-model")
                    .ghost()
                    .small()
                    .h(layout::CONTROL)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_2)
                            .text_size(TEXT)
                            .child(crate::agent_icons::agent_icon(&self.bot.agent, crate::style::size::icon_pixels(cx), cx))
                            .child(div().text_color(theme.muted_foreground).child(agent_name))
                            .child(div().text_color(theme.muted_foreground).child("·"))
                            .child(model_name)
                            .when_some(effort, |this, effort| {
                                this.child(div().text_color(theme.muted_foreground).child("·")).child(effort)
                            })
                            .child(Icon::new(IconName::ChevronDown).size(ICON).text_color(theme.muted_foreground)),
                    ),
            )
            .content(move |_, _, _| picker.clone())
            .into_any_element()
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
        let ready = self.ready(cx);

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
                    .child(bots::avatar(&self.bot.avatar, &self.bot.id, face, cx))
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
                                this.bot.avatar = emoji.to_string();
                                cx.notify();
                            })
                            .ok();
                        }))
                    })
                }
            });

        let model_picker = self.render_model_picker(cx);

        let access_menu = Button::new("bot-access")
            .outline()
            .app_label(access_name(&self.bot.access))
            .dropdown_caret(true)
            .dropdown_menu({
                let me = me.clone();
                let current = self.bot.access.clone();
                move |menu, _, _| {
                    ACCESS_LEVELS.iter().fold(menu, |menu, (id, name)| {
                        let me = me.clone();
                        let id = *id;
                        menu.item(crate::style::menu_item(t(name)).checked(current == id).on_click(move |_, _, cx| {
                            me.update(cx, |this, cx| {
                                this.bot.access = id.to_string();
                                cx.notify();
                            })
                            .ok();
                        }))
                    })
                }
            });

        let folder = div()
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
                            .map(|this| match &self.bot.folder {
                                Some(folder) => this.child(folder.display().to_string()),
                                None => this.text_color(theme.muted_foreground).child(t("Its own workspace, shared by all its topics")),
                            }),
                    )
                    .when(self.bot.folder.is_some(), |this| {
                        this.child(
                            Button::new("bot-folder-clear").ghost().xsmall().app_icon(IconName::X).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.bot.folder = None;
                                    cx.notify();
                                },
                            )),
                        )
                    }),
            )
            .child(
                Button::new("bot-folder")
                    .outline()
                    .app_label(t("Choose…"))
                    .on_click(cx.listener(|this, _, window, cx| this.choose_folder(window, cx))),
            );

        // A new bot asks only for a face, a name and its model; the rest is
        // there when it is edited.
        let editing = self.editing;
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
                            .when(!editing, |this| {
                                this.child(div().text_size(TEXT).text_color(theme.muted_foreground).child(t("Name")))
                            })
                            .child(Input::new(&self.name).text_size(TEXT))
                            .when(editing, |this| this.child(Input::new(&self.description).text_size(TEXT))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(layout::SPACE_1)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(layout::SPACE_3)
                            .child(div().w(px(56.)).flex_none().text_size(TEXT).text_color(theme.muted_foreground).child(t("Model")))
                            .child(model_picker)
                            .when(editing, |this| this.child(div().flex_1()).child(access_menu)),
                    )
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(t("What it runs on unless a chat picks another.")),
                    ),
            )
            .when(editing, |this| {
                this.child(field(
                    "Instructions",
                    Some("Sent at the start of each of its conversations."),
                    div()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.input)
                        .child(Textarea::new(&self.instructions).text_size(TEXT).appearance(false).bordered(false)),
                    cx,
                ))
                .child(field("Working folder", None, folder, cx))
            })
            .when_some(self.memory.as_ref().map(|(_, editor)| editor.clone()), |this, memory| {
                this.child(field(
                    "Memory",
                    Some("What it noted to keep across its conversations. Edit or delete anything wrong."),
                    div()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.input)
                        .child(Textarea::new(&memory).text_size(TEXT).appearance(false).bordered(false)),
                    cx,
                ))
            })
            .child(
                div()
                    .mt(layout::SPACE_2)
                    .flex()
                    .justify_end()
                    .gap(layout::SPACE_2)
                    .when(self.editing, |this| {
                        let dir = crate::paths::bot_dir(&self.bot.id);
                        this.child(
                            Button::new("bot-open-folder")
                                .ghost()
                                .app_icon(IconName::FolderOpen)
                                .app_label(t("Open bot folder"))
                                .on_click(move |_, _, cx| {
                                    cx.open_with_system(&dir);
                                }),
                        )
                        .child(div().flex_1())
                    })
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
                            .app_label(t(if self.editing { "Save" } else { "Create bot" }))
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
