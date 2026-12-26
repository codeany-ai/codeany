//! Agent mode: a list of threads and a conversation with a coding agent.

use crate::style::AppButtonStyle as _;

mod bots_ui;
mod choice_card;
mod ui_cards;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
};

use agl::protocol::AgentInfo;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{InputEvent, Textarea, TextareaState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu},
    WindowExt as _,
    popover::Popover,
    Disableable as _,
    shimmer::ShimmerText,
    spinner::Spinner,
    text::{RenderedText, TextView, TextViewState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use std::{cell::{Ref, RefCell, RefMut}, rc::Rc};

use codeany_core::turn_cards::{
    AutomationSetupCard, ConnectorCardData, ConnectorCardStatus, extract_automation_setup_cards,
    extract_choice_card_from_text, extract_connector_cards,
};
use codeany_core::ui_cards::{MessageSegment, has_ui_cards, split_message_ui_segments};
use crate::hub::{Hub, HubEvent, PendingPrompt, PromptState, Shared};

use crate::{
    agent_icons::{agent_color, agent_icon},
    agl_bridge,
    file_tree::DraggedFile,
    git::ProjectGit,
    chat_tabs::{TabItem, TabSet},
    i18n::{t, tf},
    image_clipboard::copy_image_menu,
    model_picker::{ModelPicker, ModelPickerEvent, RunnerDevice, model_display_name},
    project_avatar::{ProjectAvatar, avatar_size},
    project_dialog::{ProjectDialog, ProjectDialogEvent},
    project_filter::{ProjectFilter, ProjectFilterEvent, ProjectSelection},
    workspace_switcher::{MenuDevice, WorkspaceMenu, WorkspaceMenuEvent},
    remote,
    tasks::{RunContext, ScheduledTask},
    project_picker::{ProjectPicker, ProjectPickerEvent, ProjectPickerSelection},
    threads::{
        ACCESS_LEVELS, CacheMiss, ChatItem, Thread, ToolStatus, TurnUsage, access_name, agent_name,
        UserMessage, clock_time, display_title, is_image_path,
        Worktree, format_tokens, now_secs, project_label, save_pasted_image,
    },
};
use crate::style::{
    layout,
    size::{TEXT, ICON},
};

/// Threads listed per project before "Show more".
const THREADS_PER_PROJECT: usize = 8;
const SIDEBAR_PROJECT_LIMIT: usize = 5;

/// Whether an error string represents a user-initiated interruption rather than
/// a model/agent failure.
pub(crate) fn is_interrupted_error(text: &str) -> bool {
    text.trim() == "Interrupted"
}

/// An error line for display. The errors CodeAny writes itself are stored in
/// English and shown in the current language; agents' own errors pass through.
pub fn display_error(text: &str) -> String {
    match text {
        "Interrupted" => t("Interrupted").into(),
        "The turn failed" => t("The turn failed").into(),
        other => other.to_string(),
    }
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Which section the Agent sidebar currently shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SidebarTab {
    Projects,
    Bots,
    Terminal,
}

impl SidebarTab {
    fn from_setting(value: Option<&str>) -> Self {
        match value {
            Some("bots") => Self::Bots,
            Some("terminal" | "terminals") => Self::Terminal,
            _ => Self::Projects,
        }
    }

    fn as_setting(self) -> &'static str {
        match self {
            Self::Projects => "projects",
            Self::Bots => "bots",
            Self::Terminal => "terminal",
        }
    }
}

/// What a tab in the unified workspace header shows.
pub struct ChatTab {
    /// The thread it shows; `None` for a new thread or terminal tab.
    pub id: Option<u64>,
    /// The terminal canvas ID (`TerminalTab.id`) when this is a terminal tab.
    pub terminal_id: Option<String>,
    pub title: String,
    pub icon: ChatTabIcon,
    pub running: bool,
}

#[derive(Clone)]
pub enum ChatTabIcon {
    New,
    Agent(String),
    Bot { id: String, avatar: String },
    Group(u64),
    Terminal(String),
}

pub(crate) struct GroupOverview {
    pub thread: u64,
    pub title: String,
    pub member_names: Vec<String>,
    pub member_count: usize,
    pub shared_access: Option<String>,
    pub folder: Option<PathBuf>,
    pub editable: bool,
}

impl ChatTab {
    fn from_item(item: &TabItem, state: &Shared) -> Self {
        match item {
            TabItem::Thread(id) => Self::from_thread(*id, state),
            TabItem::Terminal { terminal } => Self {
                id: None,
                terminal_id: Some(terminal.clone()),
                title: String::new(),
                icon: ChatTabIcon::Terminal(terminal.clone()),
                running: false,
            },
        }
    }

    fn from_thread(id: Option<u64>, state: &Shared) -> Self {
        let Some(thread) = id.and_then(|id| state.thread(id)) else {
            return Self {
                id,
                terminal_id: None,
                title: t("New thread").into(),
                icon: ChatTabIcon::New,
                running: false,
            };
        };
        let running = state.is_busy(thread.id);
        if thread.is_bot_chat()
            && let Some(bot) = thread.bot.as_deref().and_then(|id| state.store.bot(id))
        {
            return Self {
                id,
                terminal_id: None,
                title: bot.name.clone(),
                icon: ChatTabIcon::Bot { id: bot.id.clone(), avatar: bot.avatar.clone() },
                running: running || !state.group_busy(thread.id).is_empty(),
            };
        }
        if thread.is_group_chat() {
            return Self {
                id,
                terminal_id: None,
                title: state.store.group_of(thread).map_or(&thread.title, |group| &group.name).clone(),
                icon: ChatTabIcon::Group(thread.id),
                running: running || !state.group_busy(thread.id).is_empty(),
            };
        }
        Self {
            id,
            terminal_id: None,
            title: display_title(&thread.title),
            icon: ChatTabIcon::Agent(thread.agent.clone()),
            running,
        }
    }
}

/// The agent the private composer's picker can open. Keep an installed
/// selection even if it was later disabled for new chats. When the chosen
/// CLI is missing, the fallback is offered for explicit selection only.
fn private_chat_selection(
    thread: &Thread,
    detected: Option<&[AgentInfo]>,
    enabled: &[String],
    preferred: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    if crate::bots::is_cloud_provider(&thread.agent) {
        return (Some(thread.agent.clone()), thread.model.clone(), None);
    }
    let agents = detected.unwrap_or_default();
    if agents.iter().any(|a| a.available && a.id == thread.agent) {
        return (Some(thread.agent.clone()), thread.model.clone(), thread.effort.clone());
    }
    (crate::bots::available_agent(agents, enabled, preferred).map(|a| a.id.clone()), None, None)
}

fn needs_private_agent_choice(thread: &Thread, offered: Option<&str>) -> bool {
    if crate::bots::is_cloud_provider(&thread.agent) {
        return false;
    }
    thread.is_bot_chat() && !thread.agent.is_empty() && offered != Some(thread.agent.as_str())
}

pub(crate) enum BotModelState {
    Detecting,
    Failed,
    EnableAgents,
    InstallLocal,
    NoneInstalled,
    Ready {
        agent: String,
        label: String,
        effort: Option<String>,
        running: bool,
    },
}

/// Keep the chosen order within each group. A visible thread counts even
/// when its timestamp is zero. Return the first empty project's index.
fn prioritize_projects_with_threads(
    projects: &mut [PathBuf],
    latest_activity: &HashMap<PathBuf, u64>,
) -> usize {
    projects.sort_by_key(|path| !latest_activity.contains_key(path));
    projects.partition_point(|path| latest_activity.contains_key(path))
}

/// Drag preview for reordering a project row in the left sidebar.
#[derive(Clone)]
struct DraggedProject {
    path: PathBuf,
    name: SharedString,
    icon: Option<crate::threads::ProjectIcon>,
}

impl Render for DraggedProject {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .h(layout::SIDEBAR_NAV_ROW)
            .max_w(px(220.))
            .px_3()
            .rounded(px(10.))
            .bg(theme.popover.opacity(0.95))
            .border_1()
            .border_color(theme.primary.opacity(0.45))
            .shadow_lg()
            .flex()
            .items_center()
            .gap_2()
            .text_size(TEXT)
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(ProjectAvatar {
                project: self.path.clone(),
                name: self.name.clone(),
                icon: self.icon.clone(),
                size: None,
            })
            .child(div().min_w_0().truncate().child(self.name.clone()))
    }
}

pub enum AgentPanelEvent {
    OpenFile { machine: Option<String>, path: PathBuf },
    OpenDirectory { machine: Option<String>, path: PathBuf },
    OpenUrl { machine: Option<String>, url: String },
    OpenGenerativeUi { thread_id: u64, title: String, card: codeany_core::ui_cards::UiCard },
    OpenProjectInEditor { machine: Option<String>, project: PathBuf },
    SwitchProject(Option<PathBuf>),
    /// The unified workspace tab bar activated a terminal tab (spawn & focus it).
    ActivateTerminalTab(String),
    TurnFinished,
    /// The top visible turn row changed as the user scrolled the transcript.
    ScrollTurnChanged(usize),
    /// A scheduled task was added, changed, removed, or ran.
    TasksChanged,
    /// Open a terminal on `machine` (`None` = this device), optionally running `command`.
    RunInTerminal { machine: Option<String>, command: Option<String> },
    /// Move an existing agent operation into a terminal tab.
    ShowAgentOperation(SharedString, Entity<crate::surfaces::TerminalSurface>),
    /// Open Settings → Agents for `machine` (`None` = this device).
    OpenAgentSettings(Option<String>),
    /// Open Settings → Integrations → Cloud Agent for `machine` (`None` = this device).
    OpenCloudAgentSettings(Option<String>),
    /// Open Settings → Integrations → Grok Bot for `machine` (`None` = this device).
    OpenGrokBotSettings(Option<String>),
    /// Open Settings → Browser & Computer (for the given device, or this device).
    OpenAutomationSettings(Option<String>),
    /// Open Settings → Workspaces.
    OpenWorkspaceSettings,
    /// Open Settings → Scheduled tasks on the task with this id.
    OpenTask(String),
    /// Close the top-right overview popover (e.g. after picking a bot's model there).
    CloseOverview,
    /// Open the top-right overview popover directly on the model picker (for bot chats).
    OpenOverviewModelPicker,
    #[cfg(feature = "artifacts")]
    OpenArtifacts,
}

#[derive(Clone, Debug)]
enum RemoteLookup<T> {
    Pending,
    Ready(T),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct MarkdownCacheKey {
    thread_id: u64,
    item_ix: usize,
    part: u16,
}

struct CachedMarkdownEntry {
    row: usize,
    live: bool,
    source: SharedString,
    state: Entity<TextViewState>,
    last_rendered: RenderedText,
    _observe: Subscription,
}

/// Persistent `TextViewState` cache for the active chat thread's markdown
/// blocks. Keeping states off `window.use_keyed_state` stops rows from losing
/// their parsed document when they leave overdraw, and lets `ListState` wait
/// for >4 KB async parses before caching a row's height.
#[derive(Default)]
struct ChatMarkdownCache {
    thread_id: Option<u64>,
    entries: HashMap<MarkdownCacheKey, CachedMarkdownEntry>,
    row_keys: HashMap<usize, Vec<MarkdownCacheKey>>,
}

impl ChatMarkdownCache {
    fn reset(&mut self, thread_id: u64) {
        self.thread_id = Some(thread_id);
        self.entries.clear();
        self.row_keys.clear();
    }

    fn contains(&self, thread_id: u64, item_ix: usize, part: u16) -> bool {
        self.entries.contains_key(&MarkdownCacheKey { thread_id, item_ix, part })
    }

    fn register_row_key(&mut self, row: usize, key: MarkdownCacheKey) {
        let keys = self.row_keys.entry(row).or_default();
        if !keys.contains(&key) {
            keys.push(key);
        }
    }

    fn is_row_ready(&self, row: usize, cx: &App) -> bool {
        let Some(keys) = self.row_keys.get(&row) else {
            return true;
        };
        keys.iter().all(|key| {
            let Some(entry) = self.entries.get(key) else {
                return true;
            };
            let rendered = entry.state.read(cx).rendered_text();
            let owner_ready = if entry.live {
                entry.source.is_empty() || !rendered.source().is_empty()
            } else {
                rendered.source() == entry.source.as_ref()
            };
            owner_ready && crate::style::code_blocks_ready(entry.state.entity_id().as_u64(), cx)
        })
    }
}

/// The thread the rows are of, its turns, and a cheap signature of each
/// row, to tell the list which rows to measure again.
pub struct AgentPanel {
    /// What every window shares (`crate::hub`), and the same state to read
    /// without going through the app context.
    hub: Entity<Hub>,
    shared: Rc<RefCell<Shared>>,
    /// The workspace this window shows.
    workspace: Option<String>,
    entity_id: EntityId,
    project: Option<PathBuf>,
    active: Option<u64>,
    /// The agents of `agents_machine`: the open thread's machine, or the
    /// next new thread's.
    agents: Option<Result<Vec<AgentInfo>, String>>,
    agents_machine: Option<String>,
    /// The machine the next new thread's project lives on; `None` is this one.
    machine: Option<String>,
    /// Optional separate runner device for the next new thread (`Thread.agent_machine`
    /// semantics: `None` = same as project `machine`).
    agent_machine: Option<String>,
    /// Temporary runner device being previewed inside the open `ModelPicker`.
    picker_runner: Option<Option<String>>,
    /// The composer's project/bot menu, and whether it is open.
    project_picker: Entity<ProjectPicker>,
    project_picker_open: bool,
    /// Bot picked on the new-conversation screen: sending opens its private chat.
    picked_bot: Option<String>,
    /// The workspace menu at the top of the sidebar, and whether it is open.
    workspace_menu: Entity<WorkspaceMenu>,
    workspace_menu_open: bool,
    /// The dialog that makes or renames a project, while it is up.
    project_dialog: Option<(Entity<ProjectDialog>, Subscription)>,
    /// The Projects section's filter menu, and whether it is open.
    project_filter: Entity<ProjectFilter>,
    project_filter_open: bool,
    /// The one project the sidebar shows, picked in that menu; `None` shows all.
    shown_project: ProjectSelection,
    /// The agent, model, effort and access level for the next new thread.
    agent: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    access: String,
    /// Whether a new thread on a git project gets a worktree of its own.
    use_worktree: bool,
    /// The worktree of the project a new thread goes on in, with the
    /// threads already there, instead.
    reuse_worktree: Option<Worktree>,
    picker: Entity<ModelPicker>,
    picker_open: bool,
    overview_picker_open: bool,
    /// Open composer popovers/dropdowns that could overlap a side-panel native WebView.
    open_composer_menus: HashSet<&'static str>,
    /// Threads of closed tabs, most recent last, for reopening.
    closed_tabs: Vec<TabItem>,
    /// Threads where the user opted to keep full history instead of compacting
    /// before the next send after prompt cache expiry.
    keep_full_history: HashSet<u64>,
    sidebar_tab: SidebarTab,
    /// Sidebar sections collapsed while using the unified List layout.
    collapsed_sections: HashSet<SidebarTab>,
    /// Archived threads are listed at the foot of the sidebar, folded.
    archived_expanded: bool,
    /// The background tasks above the composer are listed one by one.
    tasks_expanded: bool,
    /// Redraws once a second while a shown background task runs (its time).
    tasks_tick: Option<Task<()>>,
    all_flat_threads: bool,
    navigation_history: Vec<u64>,
    navigation_index: usize,
    all_projects: bool,
    expanded_projects: HashSet<PathBuf>,
    no_project_expanded: bool,
    /// Projects showing all their threads, not only the latest few.
    long_projects: HashSet<Option<PathBuf>>,
    /// Project currently being dragged to reorder in the sidebar.
    dragging_project: Option<PathBuf>,
    /// Last painted bounds of each visible project row, for drag-reorder hit testing.
    project_bounds: Rc<RefCell<HashMap<PathBuf, Bounds<Pixels>>>>,
    /// Whether live drag-reordering changed the workspace's project order since last save.
    project_order_dirty: bool,
    expanded: HashSet<(u64, usize)>,
    /// Tool groups the user opened (true) or closed (false), by first item.
    groups: HashMap<(u64, usize), bool>,
    /// "Worked for …" folds the user opened, by the turn's first work item.
    worked: HashSet<(u64, usize)>,
    /// The answer last copied, to show a check.
    copied: Option<(u64, usize)>,
    composer: Entity<TextareaState>,
    composer_view: Entity<crate::panel_views::ComposerView>,
    composer_has_text: bool,
    composer_is_artifacts: bool,
    composer_mention_active: bool,
    /// The highlighted mention suggestion, if enabled for the current edit.
    mention_selection: Option<usize>,
    /// Whether `composer` is configured to start at a single row (for bot chats).
    composer_single_line: bool,
    /// Whether the bot composer has expanded from its single-line pill into a
    /// multi-line card. Latched across soft-wrap width changes to avoid flicker.
    bot_composer_expanded: bool,
    /// Files attached to the composer, sent with the next message.
    attachments: Vec<PathBuf>,
    /// Source device ID for composer attachments dragged from a remote file tree.
    remote_attachments: HashMap<PathBuf, String>,
    git_project: Option<(Option<String>, PathBuf)>,
    project_git: Option<ProjectGit>,
    ssh_branch: Option<String>,
    git_poll: Option<Task<()>>,
    start_branch: Option<String>,
    /// The transcript, virtualized: one row per turn (and one for the
    /// "Working…" line), laid out only while in view. It follows the tail
    /// as a reply grows; scrolling up stops that, so a running turn cannot
    /// drag the reader back down, and scrolling back to the end resumes it.
    chat_list: ListState,
    /// The thread the rows are of, its turns, and a cheap signature of each
    /// row, to tell the list which rows to measure again.
    chat_thread: Option<u64>,
    chat_turns: Vec<Turn>,
    chat_pending: Vec<PendingPrompt>,
    chat_sigs: Vec<u64>,
    /// Persistent `TextViewState`s for the active chat thread's markdown rows,
    /// shared with `chat_list`'s measurement-readiness predicate.
    chat_markdown: Rc<RefCell<ChatMarkdownCache>>,
    /// Cached question rail entries `(row, question, first_paragraph_answer)`,
    /// recomputed only when `chat_turns`/`chat_sigs` change instead of every scroll frame.
    chat_rail_questions: Vec<(usize, String, String)>,
    /// Whether the transcript keeps to its end, as the list last reported.
    follow: bool,
    /// The transcript row at the top of the view, for the question rail.
    chat_top: usize,
    /// Briefly highlighted turn after jumping from the Thread Map surface.
    highlighted_turn: Option<(u64, usize)>,
    _highlight_clear: Option<Task<()>>,
    /// The question rail's mark under the pointer: its row.
    rail_hover: Option<usize>,
    /// Whether the transcript is wide enough for the question rail beside
    /// its text (as last laid out).
    rail_fits: bool,
    /// The dialog making or editing a bot, while it is up.
    bot_dialog: Option<(Entity<crate::bot_dialog::BotDialog>, Subscription)>,
    /// The dialog starting or editing a group chat, while it is up.
    group_dialog: Option<(Entity<crate::bot_dialog::GroupDialog>, Subscription)>,
    /// The bot/group chat transcript, virtualized with `ListState` so only rows
    /// in view (and a margin) are built and laid out.
    group_list: ListState,
    group_thread: Option<u64>,
    group_rows: Vec<bots_ui::GroupChatRow>,
    group_sigs: Vec<u64>,
    group_follow: bool,
    collapsed_peer_cards: HashSet<String>,
    /// Cached default workspace directory for `(machine, bot_id)` on remote devices.
    remote_bot_workspaces: RefCell<HashMap<(String, String), RemoteLookup<Option<PathBuf>>>>,
    /// Cached remote file modification times (Unix seconds) for `(machine, path)`.
    remote_file_mtimes: RefCell<HashMap<(String, PathBuf), RemoteLookup<Option<u64>>>>,
    /// Cached local preview paths for remote generated images `(machine, remote_path)`.
    remote_image_previews: RefCell<HashMap<(String, PathBuf), RemoteLookup<Option<PathBuf>>>>,
    /// Bumped whenever an async remote workspace or mtime lookup completes so
    /// virtualized remote chat rows re-measure.
    remote_probe_rev: u64,
    /// Interactive state of inline connector authorization cards, keyed by `session_id`.
    connector_card_states: HashMap<String, ConnectorCardStatus>,
    /// Connector slugs whose SVG icon fetch has already been queued.
    connector_icon_fetches: RefCell<HashSet<String>>,
    /// Bumped whenever a connector card's status or icon updates so virtualized rows re-measure.
    connector_card_rev: u64,
    /// Draft and submitted state for inline interactive choice cards, keyed by `(thread_id, item_ix)`.
    choice_card_drafts: HashMap<(u64, usize), choice_card::ChoiceCardDraft>,
    /// Bumped whenever a choice card's selection or custom input updates so virtualized rows re-measure.
    choice_card_rev: u64,
    /// State for declarative `codeany-ui` inline cards (secrets, forms, carousels, tables).
    ui_cards_state: RefCell<ui_cards::UiCardsStore>,
    /// Bumped whenever a `codeany-ui` card updates so virtualized rows re-measure.
    ui_card_rev: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<AgentPanelEvent> for AgentPanel {}

impl AgentPanel {
    /// A window's panel, on `workspace`; else on the one used last, or one
    /// no other window shows.
    pub fn new(workspace: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 12)
                .submit_on_enter(true)
                .placeholder(t("Ask anything, or describe a change to make"))
        });
        let picker = cx.new(|cx| ModelPicker::new(window, cx));
        let project_picker = cx.new(|cx| ProjectPicker::new(window, cx));
        let project_filter = cx.new(|cx| ProjectFilter::new(window, cx));
        let workspace_menu = cx.new(|cx| WorkspaceMenu::new(window, cx));
        let composer_view = {
            let panel = cx.entity();
            cx.new(|cx| crate::panel_views::ComposerView::new(&panel, cx))
        };
        let mut subscriptions = vec![
            cx.subscribe_in(&workspace_menu, window, Self::on_workspace_menu),
            cx.subscribe(&project_filter, |this, _, event: &ProjectFilterEvent, cx| {
                match event {
                    ProjectFilterEvent::Pick(selection) => {
                        this.shown_project = selection.clone();
                        this.all_flat_threads = false;
                        match selection {
                            ProjectSelection::Project(project) => {
                                this.expanded_projects.insert(project.clone());
                            }
                            ProjectSelection::NoProject => {
                                this.no_project_expanded = true;
                            }
                            ProjectSelection::All => {}
                        }
                        this.project_filter_open = false;
                    }
                    ProjectFilterEvent::Sort(sort) => {
                        this.sm().store.project_sort = *sort;
                        this.s().store.save();
                        cx.refresh_windows();
                    }
                    ProjectFilterEvent::FlatByTime(flat) => {
                        this.sm().store.flat_project_threads = *flat;
                        this.s().store.save();
                        this.project_filter_open = false;
                        cx.refresh_windows();
                    }
                }
                cx.notify();
            }),
            cx.subscribe_in(
                &composer,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::PressEnter { shift: false, .. } => this.send(window, cx),
                        // Only redraw the isolated composer view when its chrome
                        // state actually changes (empty/non-empty send button,
                        // bot single/multi-line expansion, or group `@mention`).
                        InputEvent::Change => {
                            let (has_text, is_artifacts, mention_active, expand_changed) = {
                                let input = this.composer.read(cx);
                                let text = input.value();
                                let has_text = !text.trim().is_empty();
                                let is_artifacts = this.is_artifacts_command(&text);
                                let group_chat = this.active_thread().is_some_and(|t| t.is_group_chat());
                                let mention_active = group_chat
                                    && input.selected_range() == (input.cursor()..input.cursor())
                                    && bots_ui::has_mention_query(&text, input.cursor());
                                let expand_changed = this.composer_single_line
                                    && this.bot_composer_expanded != this.compute_bot_composer_expanded(&text, cx);
                                (has_text, is_artifacts, mention_active, expand_changed)
                            };
                            let mut dirty = false;
                            if has_text != this.composer_has_text {
                                this.composer_has_text = has_text;
                                dirty = true;
                            }
                            if is_artifacts != this.composer_is_artifacts {
                                this.composer_is_artifacts = is_artifacts;
                                dirty = true;
                            }
                            if mention_active {
                                this.mention_selection = Some(0);
                                this.composer_mention_active = true;
                                dirty = true;
                            } else if this.composer_mention_active || this.mention_selection.is_some() {
                                this.mention_selection = None;
                                this.composer_mention_active = false;
                                dirty = true;
                            }
                            if expand_changed {
                                dirty = true;
                            }
                            if dirty {
                                this.notify_composer(cx);
                            }
                        }
                        InputEvent::Blur => {
                            let had_mention = this.mention_selection.take().is_some()
                                || std::mem::take(&mut this.composer_mention_active);
                            if had_mention {
                                this.notify_composer(cx);
                            }
                        }
                        _ => {}
                    }
                },
            ),
            cx.observe(&composer, {
                let mut last_selection = 0..0;
                let mut last_wrap_rows = 1usize;
                move |this, composer, cx| {
                    let (selection, wrap_rows, text_for_expand) = {
                        let input = composer.read(cx);
                        let selection = input.selected_range();
                        let wrap_rows = input.display_map().wrap_row_count();
                        let text_for_expand = (this.composer_single_line && wrap_rows != last_wrap_rows)
                            .then(|| input.value());
                        (selection, wrap_rows, text_for_expand)
                    };
                    let mut dirty = false;
                    if selection != last_selection {
                        last_selection = selection;
                        if this.mention_selection.is_some() {
                            dirty = true;
                        }
                    }
                    if wrap_rows != last_wrap_rows {
                        last_wrap_rows = wrap_rows;
                        if let Some(text) = text_for_expand
                            && this.bot_composer_expanded != this.compute_bot_composer_expanded(&text, cx)
                        {
                            dirty = true;
                        }
                    }
                    if dirty {
                        this.notify_composer(cx);
                    }
                }
            }),
            cx.subscribe_in(&picker, window, Self::on_picker_event),
            cx.subscribe_in(&project_picker, window, Self::on_project_picker),
            // Model names and efforts arrive as the picker loads them.
            // Ignore search/hover redraws inside the picker popup.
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

        // Detecting agents starts agl and probes every CLI's version.
        cx.on_next_frame(window, |this, _, cx| {
            let machine = this.machine.clone();
            this.agents_machine = machine.clone();
            this.picker.update(cx, |picker, cx| picker.set_machine(machine.clone(), cx));
            this.detect_agents(machine, cx);
        });

        let hub = crate::hub::hub(cx);
        let shared = hub.read(cx).shared();
        subscriptions.push(cx.subscribe_in(&hub, window, Self::on_hub_event));
        subscriptions.push(cx.observe(&hub, |_, _, cx| cx.notify()));
        let window_handle = window.window_handle();
        cx.on_release({
            let shared = shared.clone();
            move |this, _| {
                let mut s = shared.borrow_mut();
                s.views.remove(&this.entity_id.as_u64());
                s.save_windows();
            }
        })
        .detach();
        crate::hub_view::prune(&mut shared.borrow_mut(), cx);
        shared.borrow_mut().store.close_hidden_chat_tabs();
        let borrowed = shared.borrow();
        let store = &borrowed.store;
        crate::style::set_typography(store.typography.clone(), cx);
        if let Some(theme) = store.theme.clone() {
            crate::style::set_choice(theme, window, cx);
        }
        // Rows well above and below the view stay laid out, so a fast
        // scroll rarely shows a row being measured.
        let group_list = ListState::new(0, ListAlignment::Top, px(1200.));
        group_list.set_follow_mode(FollowMode::Tail);
        {
            let panel = cx.weak_entity();
            group_list.set_scroll_handler(move |event, _, cx| {
                let following = event.is_following_tail;
                // `List::scroll` already notifies `ChatView`; updating the flag
                // without notifying `AgentPanel` avoids re-rendering the sidebar
                // and composer during scroll gestures.
                panel
                    .update(cx, |this, _| {
                        this.group_follow = following;
                    })
                    .ok();
            });
        }
        let chat_markdown = Rc::new(RefCell::new(ChatMarkdownCache::default()));
        let chat_list = ListState::new(0, ListAlignment::Top, px(1600.));
        chat_list.set_follow_mode(FollowMode::Tail);
        chat_list.set_item_measurement_readiness({
            let markdown = chat_markdown.clone();
            move |row, cx| markdown.borrow().is_row_ready(row, cx)
        });
        {
            let panel = cx.weak_entity();
            chat_list.set_scroll_handler(move |event, _, cx| {
                let following = event.is_following_tail;
                let top = event.visible_range.start;
                // `List::scroll` already notifies `ChatView`; updating `follow`
                // and `chat_top` without notifying `AgentPanel` keeps scroll
                // frames off `SidebarView` and `ComposerView`.
                panel
                    .update(cx, |this, cx| {
                        let moved_up = top < this.chat_top;
                        let changed_top = top != this.chat_top;
                        this.follow = following;
                        this.chat_top = top;
                        if changed_top {
                            cx.emit(AgentPanelEvent::ScrollTurnChanged(top));
                        }
                        if moved_up && let Some(id) = this.chat_thread {
                            this.prewarm_chat_markdown(id, top.saturating_sub(3)..top, cx);
                        }
                    })
                    .ok();
            });
        }
        let workspace = {
            let free = |id: &String| !borrowed.views.values().any(|v| v.workspace.as_ref() == Some(id));
            workspace
                .filter(|id| store.workspaces.iter().any(|w| &w.id == id))
                .or_else(|| store.active_workspace.clone().filter(free))
                .or_else(|| store.workspaces.iter().map(|w| w.id.clone()).find(free))
                .or_else(|| store.active_workspace.clone())
        };
        let machine = store.workspaces.iter().find(|w| Some(&w.id) == workspace.as_ref()).and_then(|w| w.device.clone());
        let (agent, model, effort, access) = (store.agent.clone(), store.model.clone(), store.effort.clone(), store.access.clone());
        let sidebar_tab = SidebarTab::from_setting(store.tab.as_deref());
        drop(borrowed);
        let entity_id = cx.entity_id();
        {
            let mut s = shared.borrow_mut();
            s.views.insert(entity_id.as_u64(), crate::hub_view::WindowRef::view(window_handle, cx.weak_entity(), workspace.clone()));
            s.save_windows();
        }
        Self {
            hub,
            shared,
            workspace,
            entity_id,
            machine: machine.clone(),
            agent_machine: None,
            picker_runner: None,
            agents_machine: machine,
            project_picker,
            project_picker_open: false,
            picked_bot: None,
            workspace_menu,
            workspace_menu_open: false,
            project_dialog: None,
            project_filter,
            project_filter_open: false,
            shown_project: ProjectSelection::All,
            agent,
            model,
            effort,
            access,
            use_worktree: false,
            reuse_worktree: None,
            picker,
            picker_open: false,
            overview_picker_open: false,
            open_composer_menus: HashSet::new(),
            closed_tabs: Vec::new(),
            keep_full_history: HashSet::new(),
            sidebar_tab,
            collapsed_sections: HashSet::new(),
            archived_expanded: false,
            tasks_expanded: false,
            tasks_tick: None,
            all_flat_threads: false,
            navigation_history: Vec::new(),
            navigation_index: 0,
            all_projects: false,
            expanded_projects: HashSet::new(),
            no_project_expanded: false,
            long_projects: HashSet::new(),
            dragging_project: None,
            project_bounds: Rc::new(RefCell::new(HashMap::new())),
            project_order_dirty: false,
            project: None,
            active: None,
            agents: None,
            expanded: HashSet::new(),
            groups: HashMap::new(),
            worked: HashSet::new(),
            copied: None,
            composer,
            composer_view,
            composer_has_text: false,
            composer_is_artifacts: false,
            composer_mention_active: false,
            mention_selection: None,
            composer_single_line: false,
            bot_composer_expanded: false,
            attachments: Vec::new(),
            remote_attachments: HashMap::new(),
            git_project: None,
            project_git: None,
            ssh_branch: None,
            git_poll: None,
            start_branch: None,
            chat_list,
            chat_thread: None,
            chat_turns: Vec::new(),
            chat_pending: Vec::new(),
            chat_sigs: Vec::new(),
            chat_markdown,
            chat_rail_questions: Vec::new(),
            follow: true,
            chat_top: 0,
            highlighted_turn: None,
            _highlight_clear: None,
            rail_hover: None,
            rail_fits: false,
            bot_dialog: None,
            group_dialog: None,
            group_list,
            group_thread: None,
            group_rows: Vec::new(),
            group_sigs: Vec::new(),
            group_follow: true,
            collapsed_peer_cards: HashSet::new(),
            remote_bot_workspaces: RefCell::new(HashMap::new()),
            remote_file_mtimes: RefCell::new(HashMap::new()),
            remote_image_previews: RefCell::new(HashMap::new()),
            remote_probe_rev: 0,
            connector_card_states: HashMap::new(),
            connector_icon_fetches: RefCell::new(HashSet::new()),
            connector_card_rev: 0,
            choice_card_drafts: HashMap::new(),
            choice_card_rev: 0,
            ui_cards_state: RefCell::new(ui_cards::UiCardsStore::default()),
            ui_card_rev: 0,
            _subscriptions: subscriptions,
        }
    }

    pub fn set_project(&mut self, project: Option<PathBuf>, cx: &mut Context<Self>) {
        // Opening an existing conversation can change the root without
        // restoring a removed project to the list.
        let listed = project.as_ref().filter(|path| {
            !self.s().store.workspaces.iter().any(|ws| Some(&ws.id) == self.workspace.as_ref() && ws.removed(path))
        });
        if let Some(project) = listed {
            // Start with the current repository's conversations visible.
            if self.project.is_none() && self.expanded_projects.is_empty() {
                self.expanded_projects.insert(project.clone());
            }
            self.sm().store.projects.retain(|p| p != project);
            self.sm().store.projects.insert(0, project.clone());
            // A folder opened here joins the workspace shown, when it is this device's.
            let active = self.workspace.clone();
            if let Some(ws) = self.sm().store.workspaces.iter_mut().find(|w| Some(&w.id) == active.as_ref() && w.device.is_none()) {
                ws.add_project(project);
            }
        } else if self.expanded_projects.is_empty() {
            self.no_project_expanded = true;
        }
        if self.s().store.last_project.as_ref() != listed || listed.is_some() {
            self.sm().store.last_project = listed.cloned();
            self.s().store.save();
        }
        if self.project == project {
            return;
        }
        self.project = project;
        if self.active.is_none() && !self.is_terminal_tab_active() {
            let current = self.tab_set_mut().current();
            self.active = current;
            if let Some(id) = current
                && self.s().thread(id).is_some_and(|t| t.machine.is_some())
            {
                self.request_remote_thread(id, true);
            }
        }
        self.sync_machine(cx);
        cx.notify();
    }

    pub fn composer_focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.read(cx).focus_handle(cx)
    }

    fn focus_composer(&self, window: &mut Window, cx: &mut App) {
        self.composer_focus_handle(cx).focus(window, cx);
    }

    /// A new thread opens in a tab of its own.
    pub fn new_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.new_tab(window, cx);
    }

    // ---- Unified Workspace Tabs ---------------------------------------------

    /// The workspace's unified row of open tabs (threads, bots, and terminals), if any yet.
    fn tab_set(&self) -> Option<Ref<'_, TabSet>> {
        let workspace = &self.workspace;
        Ref::filter_map(self.s(), |s| s.store.tabs.iter().find(|t| &t.workspace == workspace)).ok()
    }

    /// The workspace's unified row of open tabs, created (or merged from legacy per-project rows) on first use.
    fn tab_set_mut(&mut self) -> RefMut<'_, TabSet> {
        let workspace = self.workspace.clone();
        RefMut::map(self.sm(), |s| {
            let tabs = &mut s.store.tabs;
            // Collapse any legacy per-project rows for this workspace into one unified row.
            let mut primary: Option<usize> = None;
            let mut i = 0;
            while i < tabs.len() {
                if tabs[i].workspace == workspace {
                    if let Some(p) = primary {
                        let extra = tabs.remove(i);
                        tabs[p].merge_from(extra);
                    } else {
                        tabs[i].project = None;
                        primary = Some(i);
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            let ix = match primary {
                Some(ix) => ix,
                None => match tabs.iter().position(|t| t.workspace.is_none()) {
                    // Tabs from before workspaces join the first one to open them.
                    Some(ix) => {
                        tabs[ix].workspace = workspace;
                        tabs[ix].project = None;
                        ix
                    }
                    None => {
                        tabs.push(TabSet::new(None, workspace));
                        tabs.len() - 1
                    }
                },
            };
            tabs[ix].normalize();
            &mut tabs[ix]
        })
    }

    /// The currently active terminal tab ID in the unified workspace tab bar, if any.
    pub fn active_terminal_tab(&self) -> Option<String> {
        self.tab_set().and_then(|s| s.current_terminal().map(str::to_string))
    }

    /// Whether the currently active tab in the unified top bar is a terminal canvas.
    pub fn is_terminal_tab_active(&self) -> bool {
        self.active_terminal_tab().is_some()
    }

    /// Open or focus a terminal canvas tab in the unified workspace tab bar.
    pub fn open_terminal_tab(&mut self, tab_id: String, cx: &mut Context<Self>) {
        self.tab_set_mut().open_terminal(tab_id);
        self.s().store.save();
        cx.notify();
    }

    /// Remove permanently-deleted terminal tabs from all workspace tab bars and closed-tab history.
    pub fn remove_terminal_tabs(
        &mut self,
        removed_ids: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if removed_ids.is_empty() {
            return;
        }
        self.closed_tabs.retain(|item| {
            item.terminal_id()
                .is_none_or(|id| !removed_ids.iter().any(|r| r == id))
        });
        for set in &mut self.sm().store.tabs {
            set.retain_terminals(|id| !removed_ids.iter().any(|r| r == id));
        }
        self.show_active_tab(window, cx);
    }

    /// Tell the other windows what this one shows.
    fn report(&self) {
        let mut s = self.sm();
        let Some(view) = s.views.get_mut(&self.entity_id.as_u64()) else { return };
        view.active = self.active;
        if view.workspace != self.workspace {
            view.workspace = self.workspace.clone();
            s.save_windows();
        }
    }

    /// Whether any tab shows a concrete thread or terminal; a lone new tab cannot be closed.
    pub fn has_open_thread(&self) -> bool {
        self.tab_set().is_some_and(|s| s.has_open_content())
    }

    /// The workspace's active tab (at most one tab open at a time).
    pub fn tab_items(&self) -> (Vec<ChatTab>, usize) {
        let item = match self.tab_set() {
            Some(set) => set
                .current_item()
                .or_else(|| set.tabs.first())
                .cloned()
                .unwrap_or_else(TabItem::new_thread),
            None => TabItem::Thread(self.active),
        };
        let s = self.s();
        (vec![ChatTab::from_item(&item, &s)], 0)
    }

    /// Give a thread a title of the user's own.
    pub fn rename_thread(&mut self, id: u64, title: &str, cx: &mut Context<Self>) {
        let title: String = title.trim().chars().take(120).collect();
        if title.is_empty() {
            return;
        }
        if let Some(mut thread) = self.thread_mut(id) {
            thread.title = title;
        }
        self.s().store.save();
        cx.notify();
    }

    /// Show what the active tab holds (a thread, an empty new thread, or a terminal canvas).
    fn show_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.tab_set_mut().current_item().cloned();
        match current {
            Some(TabItem::Thread(Some(id))) => self.select_thread(id, window, cx),
            Some(TabItem::Terminal { terminal }) => {
                cx.emit(AgentPanelEvent::ActivateTerminalTab(terminal));
            }
            Some(TabItem::Thread(None)) | None => {
                self.active = None;
                self.sync_machine(cx);
                self.focus_composer(window, cx);
            }
        }
        self.s().store.save();
        cx.notify();
    }

    pub fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picked_bot = None;
        self.tab_set_mut().open_new();
        self.show_active_tab(window, cx);
    }

    /// Close tab `ix`, or the active one. Threads and terminals stay alive in the sidebar.
    pub fn close_tab(&mut self, ix: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let closed = {
            let mut set = self.tab_set_mut();
            let ix = ix.unwrap_or(set.active);
            set.close(ix)
        };
        if let Some(item) = closed {
            self.closed_tabs.push(item);
        }
        self.show_active_tab(window, cx);
    }

    /// Reopen the tab closed last whose thread or terminal still exists.
    pub fn reopen_tab_with(
        &mut self,
        terminal_exists: impl Fn(&str, &App) -> bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        while let Some(item) = self.closed_tabs.pop() {
            match item {
                TabItem::Thread(Some(id)) => {
                    if self.s().thread(id).is_some_and(Thread::can_open_chat) {
                        self.tab_set_mut().open(id);
                        self.show_active_tab(window, cx);
                        return;
                    }
                }
                TabItem::Terminal { terminal } => {
                    if terminal_exists(&terminal, cx) {
                        self.tab_set_mut().open_terminal(terminal);
                        self.show_active_tab(window, cx);
                        return;
                    }
                }
                TabItem::Thread(None) => {}
            }
        }
    }

    pub fn select_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_set_mut().select(ix);
        self.show_active_tab(window, cx);
    }

    pub fn select_last_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        {
            let mut set = self.tab_set_mut();
            let last = set.tabs.len().saturating_sub(1);
            set.select(last);
        }
        self.show_active_tab(window, cx);
    }

    pub fn cycle_tab(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_set_mut().cycle(delta);
        self.show_active_tab(window, cx);
    }

    /// Whether a tab of its workspace shows `id`.
    fn is_open_in_tab(&self, thread: &Thread) -> bool {
        let s = self.s();
        let workspace = s.store.workspace_of(thread).map(|w| w.id.clone());
        s.store
            .tabs
            .iter()
            .find(|s| s.workspace == workspace)
            .is_some_and(|s| s.contains_thread(thread.id))
    }


    pub fn active_thread_id(&self) -> Option<u64> {
        self.active
    }

    pub fn active_turn_row(&self) -> usize {
        self.chat_top
    }

    /// Scroll the transcript to turn row `turn_ix` of `thread_id` and briefly
    /// highlight it.
    pub fn scroll_to_turn(&mut self, thread_id: u64, turn_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.active != Some(thread_id) {
            self.select_thread(thread_id, window, cx);
        }
        self.sync_chat_rows(thread_id, cx);
        let row = turn_ix.min(self.chat_turns.len().saturating_sub(1));
        self.follow = false;
        self.chat_top = row;
        self.highlighted_turn = Some((thread_id, row));
        self.chat_list.scroll_to(ListOffset {
            item_ix: row,
            offset_in_item: px(0.),
        });
        cx.emit(AgentPanelEvent::ScrollTurnChanged(row));
        self._highlight_clear = Some(cx.spawn(async move |this, cx| {
            crate::rt::sleep(std::time::Duration::from_millis(1600)).await;
            let _ = this.update(cx, |this, cx| {
                if this.highlighted_turn == Some((thread_id, row)) {
                    this.highlighted_turn = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn active_thread(&self) -> Option<Ref<'_, Thread>> {
        let id = self.active?;
        Ref::filter_map(self.s(), |s| s.thread(id)).ok()
    }

    /// The shared state, to read; never held across a change to it.
    fn s(&self) -> Ref<'_, Shared> {
        self.shared.borrow()
    }

    /// The shared state, to change.
    fn sm(&self) -> RefMut<'_, Shared> {
        self.shared.borrow_mut()
    }

    fn thread_mut(&mut self, id: u64) -> Option<RefMut<'_, Thread>> {
        RefMut::filter_map(self.sm(), |s| s.thread_mut(id)).ok()
    }

    fn agent_display_name(&self, id: &str) -> String {
        match &self.agents {
            Some(Ok(agents)) => agents
                .iter()
                .find(|a| a.id == id)
                .map(|a| a.name.clone())
                .unwrap_or_else(|| agent_name(id)),
            _ => agent_name(id),
        }
    }

    /// Every thread, for the search palette.
    pub fn threads(&self) -> Ref<'_, [Thread]> {
        Ref::map(self.s(), |s| s.store.threads.as_slice())
    }

    pub(crate) fn is_visible_thread(&self, thread: &Thread) -> bool {
        self.s().is_visible_thread(thread)
    }

    /// Projects opened, most recent first.
    pub fn recent_projects(&self) -> Ref<'_, [PathBuf]> {
        Ref::map(self.s(), |s| s.store.projects.as_slice())
    }

    /// The folder a window opens on when it is given none: the last one
    /// opened, if this window's workspace is this device's and has it (or
    /// has no folders yet); else that workspace's first folder still here.
    /// None for a workspace on another device: its folders are there.
    pub fn default_root(&self) -> Option<PathBuf> {
        let s = self.s();
        let ws = s.store.workspaces.iter().find(|w| Some(&w.id) == self.workspace.as_ref());
        let last = s.store.last_project.clone().filter(|p| p.is_dir() && !ws.is_some_and(|ws| ws.removed(p)));
        match ws {
            Some(ws) if ws.device.is_some() => None,
            Some(ws) if !ws.projects.is_empty() && !last.as_ref().is_some_and(|p| ws.projects.contains(p)) => {
                ws.projects.iter().find(|p| p.is_dir()).cloned().or(last)
            }
            _ => last,
        }
    }

    pub fn select_thread(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let (project, remote, machine, home, is_bot_space) = {
            let s = self.s();
            let Some(thread) = s.thread(id).filter(|t| t.can_open_chat()) else {
                return;
            };
            (
                thread.project.clone(),
                thread.machine.is_some(),
                thread.machine.clone(),
                s.store.workspace_of(thread).map(|w| w.id.clone()),
                thread.is_bot_space(),
            )
        };
        // Another window shows the thread's workspace: it opens it there.
        if let Some(home) = home.as_deref().filter(|home| Some(*home) != self.workspace.as_deref()) {
            if self.hand_off(home, move |panel, window, cx| panel.select_thread(id, window, cx), cx) {
                return;
            }
        }
        if self.navigation_history.get(self.navigation_index) != Some(&id) {
            if !self.navigation_history.is_empty() {
                self.navigation_history.truncate(self.navigation_index + 1);
            }
            self.navigation_history.push(id);
            self.navigation_index = self.navigation_history.len() - 1;
        }
        // The sidebar shows the workspace the thread is in.
        let switched = home.is_some() && home != self.workspace;
        if switched {
            self.workspace = home;
            self.shown_project = ProjectSelection::All;
            self.machine = machine;
            self.remember_workspace();
        } else if home.is_none() && self.machine != machine {
            self.machine = machine;
        }
        self.active = Some(id);
        self.picked_bot = None;
        if is_bot_space && !self.sidebar_tabs().bots {
            self.set_sidebar_tab_enabled(SidebarTab::Bots, true, cx);
        }
        if self.sm().unread.remove(&id) {
            let _ = crate::desktop_core::client::action(crate::desktop_core::Action::Read(id));
        }
        if remote {
            self.request_remote_thread(id, true);
        }
        // A folder on another machine is not one to open here: clear any stale
        // local project when moving onto a remote thread so tabs aren't filed under it.
        if remote && self.project.is_some() {
            cx.emit(AgentPanelEvent::SwitchProject(None));
            self.project = None;
        } else if !remote && project != self.project {
            cx.emit(AgentPanelEvent::SwitchProject(project.clone()));
            self.project = project;
        }
        // Keep at most one tab open: show this thread in the active tab.
        self.tab_set_mut().navigate(id);
        self.report();
        self.sync_machine(cx);
        self.pin_to_bottom(cx);
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Do `f` in the window that shows workspace `id`, if another one does,
    /// bringing it to the front; `false` when none does.
    fn hand_off(
        &self,
        workspace: &str,
        f: impl FnOnce(&mut AgentPanel, &mut Window, &mut Context<AgentPanel>) + 'static,
        cx: &mut Context<Self>,
    ) -> bool {
        crate::hub_view::prune(&mut self.sm(), cx);
        let Some(view) = self.s().view_of(workspace, self.entity_id.as_u64()) else {
            return false;
        };
        cx.defer(move |cx| {
            let target = crate::hub_view::WindowRef::of(&view);
            let panel = target.panel.clone();
            target
                .window
                .update(cx, |_, window, cx| {
                    window.activate_window();
                    panel.update(cx, |panel, cx| f(panel, window, cx)).ok();
                })
                .ok();
        });
        true
    }

    /// New windows open on the workspace and device used last.
    fn remember_workspace(&mut self) {
        let mut s = self.sm();
        s.store.active_workspace = self.workspace.clone();
        s.store.machine = self.machine.clone();
        s.store.save();
    }

    pub fn can_navigate(&self, forward: bool) -> bool {
        if forward {
            self.navigation_index + 1 < self.navigation_history.len()
        } else {
            self.navigation_index > 0
        }
    }

    pub fn navigate(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_navigate(forward) { return; }
        if forward { self.navigation_index += 1; } else { self.navigation_index -= 1; }
        let id = self.navigation_history[self.navigation_index];
        self.select_thread(id, window, cx);
    }

    /// Go to the end of the transcript and follow it again. The list keeps
    /// to the end itself while rows below lay out (markdown grows a row
    /// after its first frame).
    fn pin_to_bottom(&mut self, cx: &mut Context<Self>) {
        self.follow = true;
        self.chat_list.set_follow_mode(FollowMode::Tail);
        cx.notify();
    }

    /// Keep to the end of the transcript if the reader is still following it.
    fn follow_to_bottom(&mut self) {
        if self.follow && self.chat_list.is_following_tail() {
            self.chat_list.scroll_to_end();
        }
        if self.group_follow && self.group_list.is_following_tail() {
            self.group_list.scroll_to_end();
        }
    }

    /// Measure every transcript row again (the theme or text size changed).
    pub fn remeasure_chat(&self) {
        self.chat_list.remeasure();
        self.group_list.remeasure();
    }

    pub(super) fn notify_composer(&self, cx: &mut Context<Self>) {
        self.composer_view.update(cx, |_, cx| cx.notify());
    }

    pub(crate) fn render_active_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let active_id = self
            .active_thread()
            .filter(|t| {
                t.group.is_some()
                    || !t.items.is_empty()
                    || self.s().pending_prompts.contains_key(&t.id)
            })
            .map(|t| t.id);
        let (is_bot_composer, placeholder_name) = active_id
            .and_then(|id| {
                let s = self.s();
                let t = s.thread(id)?;
                let is_bot = t.is_bot_chat() || t.is_group_chat();
                let name = is_bot
                    .then(|| {
                        t.bot
                            .as_deref()
                            .and_then(|bid| s.store.bot(bid).map(|b| b.name.clone()))
                            .or_else(|| {
                                let title = display_title(&t.title);
                                (!title.is_empty()).then_some(title)
                            })
                    })
                    .flatten();
                Some((is_bot, name))
            })
            .unwrap_or((false, None));
        self.sync_composer_for_mode(placeholder_name, is_bot_composer, window, cx);
        let composer_text = self.composer.read(cx).value();
        self.composer_has_text = !composer_text.trim().is_empty();
        self.composer_is_artifacts = self.is_artifacts_command(&composer_text);
        if is_bot_composer {
            self.update_bot_composer_expanded(&composer_text, cx);
        }
        let s = self.s();
        let thread = active_id.and_then(|id| s.thread(id));
        self.render_composer(thread, window, cx)
    }

    fn delete_thread(&mut self, id: u64, cx: &mut Context<Self>) {
        self.remove_thread(id, true, cx);
    }

    /// Delete after asking: unlike archiving, it cannot be undone.
    fn confirm_delete(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some((title, own_folder)) = self
            .s()
            .thread(id)
            .map(|t| (t.title.clone(), t.project.is_none() && t.machine.is_none() && !t.is_bot_space()))
        else {
            return;
        };
        let message = tf("Delete “{title}”?", &[("title", title)]);
        // One with no project takes its own folder with it.
        let detail = if own_folder {
            t("The conversation is removed for good, with its folder and the files made in it. To hide it but keep them, archive it instead.")
        } else {
            t("The conversation is removed for good. To hide it but keep it, archive it instead.")
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            Some(detail),
            &[PromptButton::ok(t("Delete")), PromptButton::cancel(t("Cancel"))],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                this.update(cx, |this, cx| this.delete_thread(id, cx)).ok();
            }
        })
        .detach();
    }

    /// Drop a thread; `propagate` also deletes it on the device it runs on.
    fn remove_thread(&mut self, id: u64, propagate: bool, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.remove_thread(id, propagate, cx));
    }



    /// Take the images in a paste; `true` when there were any, so the
    /// textarea leaves the rest of the paste alone.
    fn paste(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) -> bool {
        let mut pasted = false;
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    if let Some(path) = save_pasted_image(image) {
                        self.attachments.push(path);
                        pasted = true;
                    }
                }
                // Image files copied in Finder are attached where they are.
                ClipboardEntry::ExternalPaths(paths) => {
                    for path in paths.paths().iter().filter(|p| is_image_path(p)) {
                        if !self.attachments.contains(path) {
                            self.attachments.push(path.clone());
                        }
                        pasted = true;
                    }
                }
                ClipboardEntry::String(_) => {}
            }
        }
        if pasted {
            cx.notify();
        }
        pasted
    }

    fn project_target(&self, thread: Option<&Thread>) -> Option<(Option<String>, PathBuf)> {
        let (machine, project) = match thread {
            Some(thread) => (thread.machine.clone(), thread.project.clone()),
            None => match &self.machine {
                Some(machine) => (Some(machine.clone()), self.s().store.remote_dirs.get(machine).cloned()),
                None => (None, self.project.clone()),
            },
        };
        project.map(|project| (machine, project))
    }

    fn poll_project_git(&mut self, target: Option<(Option<String>, PathBuf)>, cx: &mut Context<Self>) {
        if self.git_project == target {
            return;
        }
        self.git_project = target.clone();
        self.project_git = None;
        self.ssh_branch = None;
        self.start_branch = None;
        self.reuse_worktree = None;
        self.git_poll = target.map(|(machine, path)| cx.spawn(async move |this, cx| {
            loop {
                if let Some(machine) = machine.as_deref().filter(|machine| crate::ssh::is_ssh(machine) && !crate::ssh::keeps_own(machine)) {
                    let branch = crate::ssh::current_branch(machine, &path).await;
                    if this.update(cx, |this, cx| {
                        if let Ok(branch) = branch
                            && branch != this.ssh_branch
                        {
                            this.ssh_branch = branch;
                            cx.notify();
                        }
                    }).is_err() {
                        break;
                    }
                    cx.background_executor().timer(std::time::Duration::from_secs(5)).await;
                    continue;
                }
                let git = match machine.as_deref() {
                    Some(machine) => agl_bridge::backend_for(Some(machine), crate::sync::SERVICE)
                        .call("git.project", serde_json::json!({ "path": path }))
                        .await
                        .ok()
                        .and_then(|reply| serde_json::from_value::<Option<ProjectGit>>(reply).ok()),
                    None => {
                        let path = path.clone();
                        Some(cx.background_executor().spawn(async move { ProjectGit::read(&path) }).await)
                    }
                };
                if this.update(cx, |this, cx| {
                    if let Some(git) = git
                        && git != this.project_git
                    {
                        this.project_git = git;
                        cx.notify();
                    }
                }).is_err() {
                    break;
                }
                cx.background_executor().timer(std::time::Duration::from_secs(5)).await;
            }
        }));
    }

    /// Pick files to attach: images show as pictures, other files by name.
    fn attach_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(t("Attach").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            this.update(cx, |this, cx| this.attach_files(paths, cx)).ok();
        })
        .detach();
    }

    fn attach_files(&mut self, paths: impl IntoIterator<Item = PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            self.remote_attachments.remove(&path);
            if !self.attachments.contains(&path) {
                self.attachments.push(path);
            }
        }
        cx.notify();
    }

    fn attach_dragged_file(&mut self, machine: Option<String>, path: PathBuf, cx: &mut Context<Self>) {
        match machine {
            Some(device) => {
                self.remote_attachments.insert(path.clone(), device);
                if !self.attachments.contains(&path) {
                    self.attachments.push(path);
                }
                cx.notify();
            }
            None => self.attach_files([path], cx),
        }
    }

    fn remove_attachment(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.attachments.len() {
            let path = self.attachments.remove(ix);
            let was_remote = self.remote_attachments.remove(&path).is_some();
            if !was_remote {
                crate::hub::delete_pasted_images(&[path]);
            }
            cx.notify();
        }
    }


    fn is_artifacts_command(&self, text: &str) -> bool {
        cfg!(feature = "artifacts") && self.attachments.is_empty() && text.trim() == "/artifacts"
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).value().trim().to_string();
        #[cfg(feature = "artifacts")]
        if self.is_artifacts_command(&text) {
            self.composer.update(cx, |composer, cx| composer.set_value("", window, cx));
            cx.emit(AgentPanelEvent::OpenArtifacts);
            cx.notify();
            return;
        }
        if text.is_empty() && self.attachments.is_empty() {
            return;
        }

        if self.active.is_none()
            && let Some(bot) = self.active_picked_bot()
        {
            let bot_id = bot.id.clone();
            self.picked_bot = None;
            let Some(chat_id) = self.hub.update(cx, |hub, cx| hub.bot_chat(&bot_id, cx)) else {
                return;
            };
            self.select_thread(chat_id, window, cx);
        }

        let private = self.active_thread().filter(|t| t.is_bot_chat()).map(|thread| {
            let agent = self.composer_selection(Some(&thread)).0;
            (needs_private_agent_choice(&thread, agent.as_deref()), thread.agent.is_empty(), agent)
        });
        if let Some((needs_choice, unconfigured, selected)) = private {
            let Some(agent) = selected.filter(|_| !needs_choice) else { return };
            if unconfigured {
                // Persist the first choice before dispatching the topic.
                self.choose_model(agent, None, Some(None), cx);
            }
        }

        let id = match self.active {
            Some(id) => id,
            None => {
                let Some(agent) = self.agent.clone() else {
                    return;
                };
                let mut thread = match self.machine.clone() {
                    Some(machine) => {
                        let mut thread = Thread::new(
                            self.s().store.remote_dirs.get(&machine).cloned(),
                            agent,
                            self.access.clone(),
                        );
                        thread.machine_name = Some(self.machine_name(&machine, None));
                        thread.machine = Some(machine);
                        thread
                    }
                    None => Thread::new(self.project.clone(), agent, self.access.clone()),
                };
                thread.workspace = self.workspace.clone();
                if let Some(runner_id) = self.agent_machine.clone() {
                    let runner_name = if remote::is_self_id(&runner_id) {
                        remote::this_name()
                    } else {
                        self.machine_name(&runner_id, None)
                    };
                    thread.agent_machine = Some(runner_id);
                    thread.agent_machine_name = Some(runner_name);
                }
                thread.model = self.model.clone();
                thread.effort = self.effort.clone();
                thread.title = if text.is_empty() {
                    "Image".to_string()
                } else {
                    text.lines().next().unwrap_or("").chars().take(60).collect()
                };
                if self.git_project == self.project_target(None)
                    && let Some(git) = &self.project_git
                {
                    if let Some(worktree) = self.reuse_worktree.clone() {
                        // On its branch, as the threads already there are.
                        thread.worktree = Some(worktree);
                    } else {
                        if self.use_worktree {
                            thread.worktree = Some(Worktree::from_project(git, thread.id, &thread.title));
                        }
                        thread.start_branch = self.start_branch.take();
                    }
                }
                let id = thread.id;
                self.sm().store.threads.insert(0, thread);
                self.active = Some(id);
                self.picked_bot = None;
                self.tab_set_mut().navigate(id);
                id
            }
        };

        let attachment_machines: HashMap<PathBuf, String> = self
            .attachments
            .iter()
            .filter_map(|p| self.remote_attachments.get(p).map(|m| (p.clone(), m.clone())))
            .collect();
        let compact_first = !text.trim().eq_ignore_ascii_case("/compact")
            && !self.keep_full_history.contains(&id)
            && self.s().thread(id).is_some_and(|t| {
                self.resume_compaction_tokens(t, self.s().is_busy(id)).is_some()
            });
        let message = UserMessage {
            text,
            images: self.attachments.clone(),
            attachment_machines,
            compact_first,
            ..Default::default()
        };
        let group = self.s().thread(id).is_some_and(|t| t.group.is_some());
        let sent = if group {
            self.send_to_group(id, message, cx)
        } else {
            self.hub.update(cx, |hub, cx| hub.enqueue(id, message, cx))
        };
        if !sent { return; }
        self.keep_full_history.remove(&id);
        if let Some(mut thread) = self.thread_mut(id) {
            thread.resume_from_message();
        }
        self.attachments.clear();
        self.remote_attachments.clear();
        self.composer
            .update(cx, |composer, cx| composer.set_value("", window, cx));
        self.follow = true;
        self.chat_list.set_follow_mode(FollowMode::Tail);
        cx.notify();
    }

    fn can_steer(&self, id: u64) -> bool {
        self.s().can_steer(id)
    }

    fn is_busy(&self, id: u64) -> bool {
        self.s().is_busy(id)
    }

    fn dispatch_prompt(&mut self, id: u64, steer: bool, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.dispatch_prompt(id, steer, cx));
    }



    fn remove_pending_prompt(&mut self, id: u64, turn_id: &str, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.remove_pending_prompt(id, turn_id, cx));
    }

    fn retry_pending_prompt(&mut self, id: u64, turn_id: &str, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.retry_pending_prompt(id, turn_id, cx));
    }

    pub fn submit_from_surface(&mut self, thread_id: u64, prompt: String, cx: &mut Context<Self>) {
        self.resume_thread_after_card(thread_id, prompt, cx);
    }

    fn resume_thread_after_card(&mut self, thread_id: u64, prompt: String, cx: &mut Context<Self>) {
        let target_id = self
            .s()
            .thread(thread_id)
            .and_then(|t| t.member_of)
            .unwrap_or(thread_id);
        if self.s().running.contains(&thread_id) || self.s().running.contains(&target_id) {
            return;
        }
        let message = UserMessage {
            text: prompt,
            ..Default::default()
        };
        let group = self.s().thread(target_id).is_some_and(|t| t.group.is_some());
        if group {
            let _ = self.send_to_group(target_id, message, cx);
        } else {
            let _ = self.hub.update(cx, |hub, cx| hub.enqueue(target_id, message, cx));
        }
        self.follow = true;
        self.chat_list.set_follow_mode(FollowMode::Tail);
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.active else { return };
        if self.s().thread(id).is_some_and(|t| t.group.is_some()) {
            self.hub.update(cx, |hub, cx| hub.stop_group(id, cx));
            return;
        }
        self.hub.update(cx, |hub, cx| hub.stop(id, cx));
    }

    fn answer(&mut self, thread_id: u64, request_id: String, decision: &str, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.answer(thread_id, request_id, decision, cx));
    }

    // ---- Machines ---------------------------------------------------------

    /// The machine the composer's project lives on: the open thread's, or the
    /// next new thread's.
    fn context_machine(&self) -> Option<String> {
        match self.active_thread() {
            Some(thread) => thread.machine.clone(),
            None => self.machine.clone(),
        }
    }

    /// The effective runner device for the next new thread (`None` = this device).
    fn effective_new_thread_agent_machine(&self) -> Option<String> {
        match &self.agent_machine {
            Some(id) if remote::is_self_id(id) => None,
            Some(id) => Some(id.clone()),
            None => self.machine.clone(),
        }
    }

    /// The machine whose agents/models the composer and `ModelPicker` show.
    fn context_agent_machine(&self) -> Option<String> {
        if self.picker_open
            && let Some(preview) = &self.picker_runner
        {
            return preview.clone();
        }
        match self.active_thread() {
            Some(thread) => thread.effective_agent_machine(),
            None => self.effective_new_thread_agent_machine(),
        }
    }

    /// Candidate devices that can run coding agents for the current project.
    fn runner_devices(&self) -> Vec<RunnerDevice> {
        // Bot chats stay pinned to their bot's device.
        if self.active_thread().is_some_and(|t| t.is_bot_chat() || t.is_group_chat()) {
            return Vec::new();
        }
        let project_machine = self.context_machine();
        let mut out = vec![RunnerDevice {
            id: None,
            name: remote::this_name(),
            is_project_device: project_machine.is_none(),
            online: true,
        }];
        for host in self.s().hosts.iter().filter(|h| !h.ssh && !h.is_self) {
            out.push(RunnerDevice {
                id: Some(host.id.clone()),
                name: host.name.clone(),
                is_project_device: project_machine.as_deref() == Some(host.id.as_str()),
                online: host.usable(),
            });
        }
        out.sort_by(|a, b| {
            b.is_project_device
                .cmp(&a.is_project_device)
                .then_with(|| b.online.cmp(&a.online))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        out
    }

    /// Encode a chosen runner device (in this window's perspective) into
    /// `(Thread.agent_machine, Thread.agent_machine_name)` relative to `project_machine`.
    fn encode_agent_machine(
        &self,
        project_machine: Option<&str>,
        runner: Option<&str>,
    ) -> (Option<String>, Option<String>) {
        if runner == project_machine {
            return (None, None);
        }
        match runner {
            None => (remote::self_device_id(), Some(remote::this_name())),
            Some(id) => (Some(id.to_string()), Some(self.machine_name(id, None))),
        }
    }

    /// Display name of the remote runner device when Split Execution is active
    /// (i.e. the agent runs on a different device than the project folder).
    fn split_runner_label(&self, thread: Option<&Thread>) -> Option<String> {
        let (project_machine, runner_machine, fallback_name) = match thread {
            Some(t) => (
                t.machine.clone(),
                t.effective_agent_machine(),
                t.agent_machine_name.clone(),
            ),
            None => {
                let runner = self.effective_new_thread_agent_machine();
                (self.machine.clone(), runner, None)
            }
        };
        if runner_machine == project_machine {
            return None;
        }
        Some(match runner_machine {
            None => remote::this_name(),
            Some(id) => self.machine_name(&id, fallback_name.as_deref()),
        })
    }

    pub(crate) fn machine_online(&self, machine: &str) -> bool {
        self.s().machine_online(machine)
    }

    pub(crate) fn machine_name(&self, id: &str, fallback: Option<&str>) -> String {
        self.s().machine_name(id, fallback)
    }

    // ---- Scheduled tasks ----------------------------------------------------

    /// Every scheduled task of this device.
    pub(crate) fn tasks(&self) -> Vec<ScheduledTask> {
        self.s().store.tasks.clone()
    }

    /// The open thread, and the tasks that continue it or started it.
    pub(crate) fn thread_tasks(&self) -> Option<(u64, Vec<ScheduledTask>)> {
        let thread = self.active_thread()?;
        let tasks = self.s().store.tasks.iter().filter(|task| task.concerns(&thread)).cloned().collect();
        Some((thread.id, tasks))
    }

    /// How large the open thread's context was after its last turn.
    pub(crate) fn thread_context(&self) -> Option<crate::threads::ContextUsage> {
        self.active_thread()?.context
    }

    pub(crate) fn thread_title(&self, id: u64) -> Option<String> {
        self.s().thread(id).filter(|t| t.can_open_chat()).map(|t| t.title.clone())
    }

    pub(crate) fn thread_machine(&self, id: u64) -> Option<String> {
        self.s().thread(id).and_then(|t| t.machine.clone())
    }

    /// Where a task made in thread `id` sends its runs: a bot's chat to the
    /// bot, a group's to the group (their chats run no agent of their own),
    /// any other thread to itself.
    pub(crate) fn task_target_for(&self, id: u64) -> crate::tasks::Target {
        use crate::tasks::Target;
        let s = self.s();
        let Some(thread) = s.thread(id) else { return Target::Thread(id) };
        match (&thread.bot, s.store.group_of(thread)) {
            (Some(bot), _) if thread.is_bot_chat() => Target::Bot(bot.clone()),
            (None, Some(group)) if thread.is_group_chat() => Target::Group(group.id.clone()),
            _ => Target::Thread(id),
        }
    }

    /// What a task's runs go to is called: the thread, the bot, the group.
    pub(crate) fn task_target_name(&self, target: &crate::tasks::Target) -> Option<String> {
        use crate::tasks::Target;
        let s = self.s();
        match target {
            Target::NewThread => None,
            Target::Thread(id) => s.thread(*id).map(|t| t.title.clone()),
            Target::Bot(id) => s.store.bot(id).map(|b| b.name.clone()),
            Target::Group(id) => s.store.group(id).map(|g| g.name.clone()),
        }
    }

    /// What a task made now starts its threads with: thread `thread`'s own
    /// choices, or the ones under the composer for the next new thread.
    pub(crate) fn task_context(&self, thread: Option<u64>) -> Option<RunContext> {
        if let Some(id) = thread {
            return self.s().thread(id).map(RunContext::of_thread);
        }
        let project = self.picked_project(None);
        let git = self.project_git.is_some() && self.git_project == self.project_target(None);
        Some(RunContext {
            machine: self.machine.clone(),
            machine_name: self.machine.as_deref().map(|machine| self.machine_name(machine, None)),
            project,
            workspace: self.workspace.clone(),
            agent: self.agent.clone()?,
            access: self.access.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            // Going on in a worktree picked, or making one each run.
            worktree: git && self.use_worktree && self.reuse_worktree.is_none(),
            reuse_worktree: self.reuse_worktree.clone().filter(|_| git),
            start_branch: self.start_branch.clone().filter(|_| git && self.reuse_worktree.is_none()),
        })
    }

    /// What a task made for `device` starts its threads with: `thread`'s own
    /// choices, or the composer's choices when `device` matches it, or that
    /// device's defaults.
    pub(crate) fn task_context_for_device(&self, thread: Option<u64>, device: Option<&str>) -> Option<RunContext> {
        if thread.is_some() || device == self.machine.as_deref() {
            return self.task_context(thread);
        }
        let s = self.s();
        let enabled = s.store.enabled_agents_for(device);
        let key = device.map(str::to_owned);
        let agent = s
            .agents_cache
            .get(&key)
            .and_then(|r| r.as_deref().ok())
            .and_then(|list| {
                list.iter()
                    .find(|a| a.available && enabled.contains(&a.id))
                    .or_else(|| list.iter().find(|a| a.available))
                    .map(|a| a.id.clone())
            })
            .or_else(|| enabled.first().cloned())
            .or_else(|| self.agent.clone())?;
        let machine = device.map(str::to_owned);
        let machine_name = device.map(|id| s.machine_name(id, None));
        let project = device
            .and_then(|id| s.store.remote_dirs.get(id).cloned())
            .or_else(|| {
                s.store
                    .workspaces
                    .iter()
                    .find(|w| w.device.as_deref() == device)
                    .and_then(|w| w.projects.first().cloned())
            });
        let workspace = s
            .store
            .workspaces
            .iter()
            .find(|w| w.device.as_deref() == device)
            .map(|w| w.id.clone());
        Some(RunContext {
            machine,
            machine_name,
            project,
            workspace,
            agent,
            access: self.access.clone(),
            model: None,
            effort: None,
            worktree: false,
            reuse_worktree: None,
            start_branch: None,
        })
    }

    /// "Codex · GPT-5 · Mac mini · codeany-desktop · New worktree".
    pub(crate) fn task_context_label(&self, context: &RunContext, cx: &App) -> String {
        let mut parts = Vec::new();
        if !context.agent.is_empty() {
            let agent = self
                .s()
                .agents_cache
                .get(&context.machine)
                .and_then(|r| r.as_deref().ok())
                .and_then(|agents| agents.iter().find(|a| a.id == context.agent).map(|a| a.name.clone()))
                .or_else(|| {
                    self.local_agents()
                        .and_then(|agents| agents.into_iter().find(|a| a.id == context.agent).map(|a| a.name))
                })
                .unwrap_or_else(|| agent_name(&context.agent));
            parts.push(agent);
            if context.model.is_some() {
                parts.push(self.model_label(&context.agent, context.model.as_deref(), cx));
            }
        }
        parts.push(match context.machine.as_deref() {
            Some(machine) => self.machine_name(machine, context.machine_name.as_deref()),
            None => t("This device").to_string(),
        });
        parts.push(match &context.project {
            Some(project) => crate::threads::project_label(project),
            None => t("No project").to_string(),
        });
        if context.worktree {
            parts.push(t("New worktree").to_string());
        }
        if let Some(branch) = &context.start_branch {
            parts.push(branch.clone());
        }
        parts.join(" · ")
    }

    pub(crate) fn save_task(&mut self, task: ScheduledTask, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.save_task(task, cx));
    }

    pub(crate) fn delete_task(&mut self, id: &str, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.delete_task(id, cx));
    }

    pub(crate) fn set_task_enabled(&mut self, id: &str, enabled: bool, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.set_task_enabled(id, enabled, cx));
    }

    pub(crate) fn run_task_now(&mut self, id: &str, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.run_task_now(id, cx));
    }


    /// Look the account's machines up now, e.g. right after signing in.
    pub fn refresh_hosts(&mut self, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.refresh_hosts(cx));
    }

    /// Run the next new thread on `machine`; `None` is this one.
    fn set_machine(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
        // Another device has other projects.
        if machine != self.machine {
            self.shown_project = ProjectSelection::All;
            // Reset explicit runner override if it equals the newly chosen project device.
            if self.effective_new_thread_agent_machine() == machine {
                self.agent_machine = None;
            }
        }
        self.machine = machine.clone();
        self.sm().store.machine = machine;
        self.s().store.save();
        self.project_picker_open = false;
        self.picked_bot = None;
        self.picker_runner = None;
        self.sync_machine(cx);
        cx.notify();
    }

    /// Show the agents of the runner machine the composer/picker talks to.
    fn sync_machine(&mut self, cx: &mut Context<Self>) {
        let machine = self.context_agent_machine();
        let runners = self.runner_devices();
        self.picker.update(cx, |picker, cx| picker.set_runner_devices(runners, cx));
        if self.agents_machine == machine {
            // A different chat on the same device can have a different agent.
            if self.agents.is_some() {
                self.show_agents(cx);
            }
            return;
        }
        self.agents_machine = machine.clone();
        self.picker.update(cx, |picker, cx| picker.set_machine(machine.clone(), cx));
        let cached = matches!(self.s().agents_cache.get(&machine), Some(Ok(_)));
        if cached {
            self.show_agents(cx);
        } else {
            self.agents = None;
            self.picker.update(cx, |picker, cx| picker.set_agents_loading(true, cx));
            self.detect_agents(machine, cx);
        }
        cx.notify();
    }

    /// Whether an agent is offered for threads on this device (Settings → Agents).
    pub fn agent_enabled(&self, agent: &str) -> bool {
        self.agent_enabled_on(None, agent)
    }

    /// Whether an agent is offered for threads on `machine` (`None` is this device).
    pub fn agent_enabled_on(&self, machine: Option<&str>, agent: &str) -> bool {
        self.s().store.is_agent_enabled_for(machine, agent)
    }

    /// Enabled (and installed, once detected) agent ids for `machine` (`None` is this device).
    pub(crate) fn enabled_agents_for(&self, machine: Option<&str>) -> Vec<String> {
        let s = self.s();
        let enabled = s.store.enabled_agents_for(machine);
        let key = machine.map(str::to_owned);
        if let Some(Ok(list)) = s.agents_cache.get(&key) {
            return enabled
                .iter()
                .filter(|id| list.iter().any(|a| &a.id == *id && a.available))
                .cloned()
                .collect();
        }
        enabled.to_vec()
    }

    /// Display name for an agent id using detected agents if available, else
    /// the built-in registry name or a capitalized id.
    pub(crate) fn agent_display_name_on(&self, machine: Option<&str>, agent: &str) -> String {
        let key = machine.map(ToOwned::to_owned);
        if let Some(Ok(list)) = self.s().agents_cache.get(&key)
            && let Some(info) = list.iter().find(|a| a.id == agent || crate::agl_bridge::agent_base(&a.id) == agent)
        {
            return info.name.clone();
        }
        let cfg = agl::config::Config::load().unwrap_or_default();
        if let Some(def) = agl::agents::find_def(&cfg, agent) {
            return def.name;
        }
        let mut chars = agent.chars();
        match chars.next() {
            Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
            None => agent.to_string(),
        }
    }

    pub fn set_agent_enabled(&mut self, agent: &str, enabled: bool, cx: &mut Context<Self>) {
        self.set_agent_enabled_on(None, agent, enabled, cx);
    }

    pub fn set_agent_enabled_on(&mut self, machine: Option<&str>, agent: &str, enabled: bool, cx: &mut Context<Self>) {
        self.sm().store.set_agent_enabled_for(machine, agent, enabled);
        self.s().store.save();
        // Every window's picker offers what is on now.
        self.hub.update(cx, |hub, cx| hub.announce(HubEvent::AgentsChanged, cx));
    }

    pub(crate) fn workspace_machine(&self) -> Option<String> {
        self.machine.clone()
    }

    pub(crate) fn settings_devices(&self) -> Vec<(String, String)> {
        self.s().hosts.iter().filter(|host| !host.is_self && (host.shares || host.ssh))
            .map(|host| (host.id.clone(), host.name.clone())).collect()
    }

    pub(crate) fn device_agents_result(&self, machine: &str) -> Option<Result<Vec<AgentInfo>, String>> {
        self.s().agents_cache.get(&Some(machine.to_owned())).cloned()
    }

    pub(crate) fn load_device_agents(&mut self, machine: String, refresh: bool, cx: &mut Context<Self>) {
        if refresh {
            self.sm().agents_cache.remove(&Some(machine.clone()));
        }
        if self.device_agents_result(&machine).is_none() {
            self.detect_agents(Some(machine), cx);
        }
    }

    /// This machine's agents, once detected (Settings → Agents).
    pub fn local_agents(&self) -> Option<Vec<AgentInfo>> {
        match self.s().agents_cache.get(&None) {
            Some(Ok(agents)) => Some(agents.clone()),
            _ => None,
        }
    }

    /// How looking for this machine's agents went: `None` while it runs or
    /// before it has (a thread on another device looks there instead).
    pub fn local_agents_result(&self) -> Option<Result<Vec<AgentInfo>, String>> {
        self.s().agents_cache.get(&None).cloned()
    }

    /// Look for this machine's agents again, after they could not be listed.
    pub fn retry_local_agents(&mut self, cx: &mut Context<Self>) {
        self.sm().agents_cache.remove(&None);
        self.detect_agents(None, cx);
        cx.notify();
    }

    /// Look for the agents of the machine the composer talks to again, after
    /// they could not be listed.
    fn retry_agents(&mut self, cx: &mut Context<Self>) {
        let machine = self.agents_machine.clone();
        self.sm().agents_cache.remove(&machine);
        self.agents = None;
        self.detect_agents(machine, cx);
        cx.notify();
    }

    /// Look for this machine's agents again, after their settings changed.
    pub fn redetect_local_agents(&mut self, cx: &mut Context<Self>) {
        self.detect_agents(None, cx);
    }

    /// The arguments appended to an agent's launch arguments here.
    pub fn agent_args(&self, agent: &str) -> Vec<String> {
        self.s().store.agent_args.get(agent).cloned().unwrap_or_default()
    }

    pub fn set_agent_args(&mut self, agent: &str, args: Vec<String>, cx: &mut Context<Self>) {
        if args.is_empty() {
            self.sm().store.agent_args.remove(agent);
        } else {
            self.sm().store.agent_args.insert(agent.to_string(), args);
        }
        self.s().store.save();
        cx.notify();
    }

    fn detect_agents(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.detect_agents(machine, cx));
    }

    /// Hand `agents_machine`'s detected agents to the composer and picker.
    fn show_agents(&mut self, cx: &mut Context<Self>) {
        let machine = self.agents_machine.clone();
        let agents = self.s().agents_cache.get(&machine).cloned();
        self.agents = agents;
        if let Some(Ok(agents)) = &self.agents {
            let enabled = self.s().store.enabled_agents_for(machine.as_deref()).to_vec();
            let usable = |a: &AgentInfo| a.available && enabled.contains(&a.id);
            let previewing_other = self.picker_open && self.picker_runner.is_some();
            // The next new thread's agent must be one installed and enabled on its runner.
            if !previewing_other
                && machine == self.effective_new_thread_agent_machine()
                && self.agent.as_deref().is_none_or(|id| !agents.iter().any(|a| a.id == id && usable(a)))
            {
                self.agent = agents.iter().find(|a| usable(a)).map(|a| a.id.clone());
                self.model = None;
            }
            // Starred models of agents turned off stay starred, out of sight.
            let favorites: Vec<(String, String)> =
                self.s().store.favorites.iter().filter(|(a, _)| enabled.contains(a)).cloned().collect();
            let agent = self.composer_selection(self.active_thread().as_deref()).0;
            // The picker offers the enabled agents, and the open thread's
            // own even if it has been turned off since.
            let offered: Vec<AgentInfo> = agents
                .iter()
                .filter(|a| usable(a) || (!previewing_other && agent.as_deref() == Some(a.id.as_str())))
                .cloned()
                .collect();
            let runners = self.runner_devices();
            self.picker.update(cx, |picker, cx| {
                picker.set_runner_devices(runners, cx);
                picker.set_agents(&offered, cx);
                picker.set_favorites(favorites, cx);
                // Load the agent's models for its label and efforts.
                if let Some(agent) = agent.filter(|id| !id.is_empty() && offered.iter().any(|a| a.id == *id)) {
                    picker.ensure_models(&agent, cx);
                } else if let Some(first) = offered.first() {
                    picker.ensure_models(&first.id, cx);
                }
            });
        } else if matches!(&self.agents, Some(Err(_))) {
            self.picker.update(cx, |picker, cx| picker.set_agents_loading(false, cx));
        }
        cx.notify();
    }


    /// What changed in the shared state, for this window.
    fn on_hub_event(&mut self, _: &Entity<Hub>, event: &HubEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            HubEvent::TurnFinished => {
                // Re-probe remote file mtimes and inline image previews on the
                // next render so newly generated/overwritten remote files update.
                self.remote_file_mtimes.borrow_mut().clear();
                self.remote_image_previews.borrow_mut().clear();
                cx.emit(AgentPanelEvent::TurnFinished);
            }
            HubEvent::ThreadChanged(id) => {
                if self.active == Some(*id) {
                    self.follow_to_bottom();
                } else if self.group_follow
                    && self.s().thread(*id).and_then(|member| member.member_of).is_some_and(|chat| self.active == Some(chat))
                {
                    self.group_list.scroll_to_end();
                }
            }
            HubEvent::ThreadRemoved(id) => {
                let id = *id;
                let current = self.navigation_history.get(self.navigation_index).copied();
                self.navigation_history.retain(|visited| *visited != id);
                self.navigation_index = current
                    .and_then(|current| self.navigation_history.iter().position(|visited| *visited == current))
                    .unwrap_or_else(|| self.navigation_history.len().saturating_sub(1));
                if self.active == Some(id) {
                    let current = self.tab_set_mut().current();
                    self.active = current;
                    self.sync_machine(cx);
                }
            }
            HubEvent::AgentsDetected(machine) => {
                self.refresh_bot_dialog_agents(Some(machine.as_deref()), cx);
                if &self.agents_machine == machine {
                    self.show_agents(cx);
                }
            }
            HubEvent::AgentsChanged => {
                self.refresh_bot_dialog_agents(None, cx);
                self.show_agents(cx);
            }
            HubEvent::WorkspacesChanged => self.leave_gone_workspace(window, cx),
            HubEvent::TasksChanged => cx.emit(AgentPanelEvent::TasksChanged),
        }
        cx.notify();
    }

    fn on_picker_event(
        &mut self,
        _: &Entity<ModelPicker>,
        event: &ModelPickerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ModelPickerEvent::SelectRunnerDevice(runner) => {
                self.picker_runner = Some(runner.clone());
                self.sync_machine(cx);
            }
            ModelPickerEvent::Select { agent, model, effort, done } => {
                let runner = self
                    .picker_runner
                    .clone()
                    .unwrap_or_else(|| self.context_agent_machine());
                self.choose_model_on(agent.clone(), model.clone(), effort.clone(), Some(runner), cx);
                // Picking a model leaves the picker open for its effort;
                // picking the effort (or a model without any) closes it.
                if *done {
                    self.picker_open = false;
                    self.picker_runner = None;
                    if self.overview_picker_open {
                        self.overview_picker_open = false;
                        cx.emit(AgentPanelEvent::CloseOverview);
                    }
                    self.focus_composer(window, cx);
                }
            }
            ModelPickerEvent::OpenAgentSettings(machine) => {
                self.picker_open = false;
                if self.overview_picker_open {
                    self.overview_picker_open = false;
                    cx.emit(AgentPanelEvent::CloseOverview);
                }
                cx.emit(AgentPanelEvent::OpenAgentSettings(machine.clone()));
            }
            ModelPickerEvent::SignIn { machine, command } => {
                self.picker_open = false;
                if self.overview_picker_open {
                    self.overview_picker_open = false;
                    cx.emit(AgentPanelEvent::CloseOverview);
                }
                cx.emit(AgentPanelEvent::RunInTerminal {
                    machine: machine.clone(),
                    command: command.clone(),
                });
            }
            ModelPickerEvent::ToggleFavorite { agent, model } => {
                let key = (agent.clone(), model.clone());
                let favorites = {
                    let mut s = self.sm();
                    if let Some(ix) = s.store.favorites.iter().position(|f| *f == key) {
                        s.store.favorites.remove(ix);
                    } else {
                        s.store.favorites.push(key);
                    }
                    s.store.favorites.clone()
                };
                self.picker
                    .update(cx, |picker, cx| picker.set_favorites(favorites.clone(), cx));
                if let Some((dialog, _)) = &self.bot_dialog {
                    dialog.update(cx, |dialog, cx| dialog.set_favorites(favorites, cx));
                }
                self.s().store.save();
            }
        }
        cx.notify();
    }

    /// A model's display name, e.g. "Claude Sonnet 5.5"; `None` is the agent's default.
    fn model_label(&self, agent: &str, model: Option<&str>, cx: &App) -> String {
        let models = self.picker.read(cx).models(agent).unwrap_or_default();
        let info = match model {
            Some(id) => models.iter().find(|m| m.id == id),
            None => models.iter().find(|m| m.default).or_else(|| models.first()),
        };
        match (info, model) {
            (Some(info), _) => model_display_name(agent, info),
            (None, Some(id)) => id.to_string(),
            (None, None) => self.agent_display_name(agent),
        }
    }

    /// The efforts the agent's model accepts.
    fn model_efforts(&self, agent: &str, model: Option<&str>, cx: &App) -> Vec<String> {
        let models = self.picker.read(cx).models(agent).unwrap_or_default();
        match model {
            Some(id) => models.iter().find(|m| m.id == id),
            None => models.iter().find(|m| m.default).or_else(|| models.first()),
        }
        .map(|m| m.efforts.clone())
        .unwrap_or_default()
    }

    /// Pick the agent and model: for the open thread (a handoff when the
    /// agent changes), or for the next new one.
    fn choose_model(&mut self, agent: String, model: Option<String>, effort: Option<Option<String>>, cx: &mut Context<Self>) {
        self.choose_model_on(agent, model, effort, None, cx);
    }

    fn choose_model_on(
        &mut self,
        agent: String,
        model: Option<String>,
        effort: Option<Option<String>>,
        runner_override: Option<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        // Cloud-backed bots cannot have their model or runtime changed locally.
        if self.active_bot().is_some_and(|b| b.is_cloud()) {
            return;
        }
        // The default model is the one with no explicit choice.
        let model = model.filter(|m| m != "default");
        let private_chat = self.active_thread().is_some_and(|thread| thread.is_bot_chat());
        let project_machine = self.context_machine();
        let chosen_runner = if private_chat {
            None
        } else {
            runner_override.map(|r| self.encode_agent_machine(project_machine.as_deref(), r.as_deref()))
        };
        let active = {
            let s = self.s();
            self.active.filter(|id| s.thread(*id).is_some())
        };
        if let Some(id) = active {
            let Some((from_agent, from_model, from_runner_name, old_agent_machine, old_agent_machine_name)) =
                self.s().thread(id).map(|t| {
                    let runner_label = self.split_runner_label(Some(t));
                    (
                        t.agent.clone(),
                        t.model.clone(),
                        runner_label,
                        t.agent_machine.clone(),
                        t.agent_machine_name.clone(),
                    )
                })
            else {
                return;
            };
            let (new_agent_machine, new_agent_machine_name) =
                chosen_runner.clone().unwrap_or((old_agent_machine, old_agent_machine_name));
            let mut from_label = self.model_label(&from_agent, from_model.as_deref(), cx);
            if let Some(r) = from_runner_name {
                from_label = format!("{from_label} @ {r}");
            }
            let mut to_label = self.model_label(&agent, model.as_deref(), cx);
            if let Some(name) = new_agent_machine_name.as_deref() {
                to_label = format!("{to_label} @ {name}");
            }
            if let Some(mut thread) = self.thread_mut(id) {
                thread.switch_runtime(
                    agent.clone(),
                    model.clone(),
                    new_agent_machine,
                    new_agent_machine_name,
                    from_label,
                    to_label,
                );
            }
            self.follow_to_bottom();
        }
        if let Some(effort) = &effort
            && let Some(mut thread) = self.active.and_then(|id| self.thread_mut(id))
        {
            thread.effort = effort.clone();
        }
        if private_chat {
            let bot_update = self.active_thread().and_then(|thread| {
                let bot = self.s().store.bot(thread.bot.as_deref()?)?.clone();
                Some((
                    bot.id,
                    crate::desktop_core::BotProfile {
                        name: bot.name,
                        avatar: bot.avatar,
                        description: bot.description,
                        instructions: None,
                        agent: Some(agent.clone()),
                        model: model.clone(),
                        effort: thread.effort.clone(),
                        access: None,
                    },
                ))
            });
            if let Some((bot_id, profile)) = bot_update {
                self.hub.update(cx, |hub, cx| {
                    let _ = hub.edit_bot_profile(&bot_id, profile, cx);
                });
            }
        } else {
            if let Some((runner_id, _)) = chosen_runner {
                self.agent_machine = runner_id;
            }
            self.agent = Some(agent.clone());
            self.model = model.clone();
            self.sm().store.agent = Some(agent.clone());
            self.sm().store.model = model;
            if let Some(effort) = effort {
                self.effort = effort.clone();
                self.sm().store.effort = effort;
            }
        }
        self.picker.update(cx, |picker, cx| picker.ensure_models(&agent, cx));
        self.s().store.save();
        cx.notify();
    }

    pub(crate) fn picker(&self) -> Entity<ModelPicker> {
        self.picker.clone()
    }

    pub(crate) fn open_overview_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.active_bot().is_some_and(|b| b.is_cloud()) {
            return false;
        }
        let (agent, model, effort) = self.composer_selection(self.active_thread().as_deref());
        let Some(agent) = agent else {
            return false;
        };
        self.overview_picker_open = true;
        self.picker.update(cx, |picker, cx| picker.open(agent, model, effort, window, cx));
        cx.notify();
        true
    }

    pub(crate) fn close_overview_picker(&mut self) {
        self.overview_picker_open = false;
    }

    /// Open the model picker for the active conversation (in the top-right
    /// overview popover for bot chats, or in the composer for normal chats).
    pub(crate) fn request_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_bot().is_some_and(|b| b.is_cloud()) {
            return;
        }
        if self.active_thread().as_deref().is_some_and(Thread::is_bot_chat) {
            cx.emit(AgentPanelEvent::OpenOverviewModelPicker);
        } else if self.composer_selection(self.active_thread().as_deref()).0.is_some() {
            self.set_picker_open(true, window, cx);
        } else {
            cx.emit(AgentPanelEvent::OpenAgentSettings(self.agents_machine.clone()));
        }
    }

    pub(crate) fn active_bot(&self) -> Option<crate::bots::Bot> {
        let thread = self.active_thread().filter(|t| t.is_bot_chat())?;
        let id = thread.bot.as_deref()?;
        self.s().store.bot(id).cloned()
    }

    pub(crate) fn active_chat_has_bots(&self) -> bool {
        self.active_thread().is_some_and(|thread| thread.is_bot_chat() || thread.is_group_chat())
    }

    pub(crate) fn active_group_overview(&self) -> Option<GroupOverview> {
        let state = self.s();
        let thread = state.thread(self.active?).filter(|thread| thread.is_group_chat())?;
        let chat = thread.group.as_ref()?;
        let profile = state.store.group_of(thread);
        let member_names = chat.bots.iter()
            .filter_map(|id| state.store.bot(id).map(|bot| bot.name.clone()))
            .take(2)
            .collect();
        let mut member_access = chat.bots.iter().map(|id| {
            chat.members.get(id)
                .and_then(|id| state.thread(*id))
                .map(|member| member.access.as_str())
                .or_else(|| state.store.bot(id).map(|bot| bot.access.as_str()))
        });
        let shared_access = member_access.next().flatten()
            .filter(|&access| member_access.all(|other| other == Some(access)))
            .map(str::to_owned);
        Some(GroupOverview {
            thread: thread.id,
            title: profile.map_or(&thread.title, |group| &group.name).clone(),
            member_names,
            member_count: chat.bots.len(),
            shared_access,
            folder: chat.folder.clone(),
            editable: profile.is_some(),
        })
    }

    /// A plain chat on another device needs its thread id to find its working directory there.
    pub(crate) fn active_remote_chat_thread_id(&self) -> Option<u64> {
        let thread = self.active_thread()?;
        (thread.machine.is_some() && thread.project.is_none() && !thread.is_bot_space()).then_some(thread.id)
    }

    pub(crate) fn active_bot_workspace(&self) -> Option<crate::threads::Workspace> {
        let bot = self.active_bot()?;
        let s = self.s();
        s.store.bot_workspace(&bot).cloned().or_else(|| s.store.active_workspace().cloned())
    }

    pub(crate) fn active_bot_model_state(&self, cx: &App) -> BotModelState {
        let thread = self.active_thread();
        let running = thread
            .as_ref()
            .is_some_and(|t| !self.hub.read(cx).group_busy(t.id).is_empty() || self.s().running.contains(&t.id));
        if let Some(bot) = self.active_bot().filter(|b| b.is_cloud()) {
            let (agent, label) = if bot.is_grok_bot() {
                let label = match bot.model.as_deref().filter(|m| !m.trim().is_empty()) {
                    Some(auth) => format!("Grok Bot · {auth}"),
                    None => "Grok Bot".to_string(),
                };
                (crate::grok_bot::PROVIDER.to_string(), label)
            } else {
                let label = match bot.model.as_deref().filter(|m| !m.trim().is_empty()) {
                    Some(model) => format!("FastClaw · {model}"),
                    None => crate::i18n::t("FastClaw Cloud Agent").to_string(),
                };
                (crate::fastclaw::PROVIDER.to_string(), label)
            };
            return BotModelState::Ready {
                agent,
                label,
                effort: None,
                running,
            };
        }
        let (agent, model, effort) = self.composer_selection(thread.as_deref());
        let needs_choice = thread.as_deref().is_some_and(|t| needs_private_agent_choice(t, agent.as_deref()));
        match (&self.agents, agent) {
            (None, _) => BotModelState::Detecting,
            (Some(Err(_)), _) => BotModelState::Failed,
            (Some(Ok(agents)), None) if agents.iter().any(|a| a.available) => BotModelState::EnableAgents,
            (Some(Ok(_)), None) if self.agents_machine.is_none() => BotModelState::InstallLocal,
            (Some(Ok(_)), None) => BotModelState::NoneInstalled,
            (Some(Ok(_)), Some(agent)) => {
                let unknown_default = model.is_none()
                    && !self.picker.read(cx).models(&agent).is_some_and(|models| models.iter().any(|m| m.default));
                let icon_agent = thread
                    .as_deref()
                    .filter(|_| needs_choice)
                    .map_or(agent.as_str(), |t| t.agent.as_str())
                    .to_string();
                let label = if let Some(t) = thread.as_deref().filter(|_| needs_choice) {
                    format!("{} · {}", self.model_label(&t.agent, t.model.as_deref(), cx), crate::i18n::t("Not installed"))
                } else if unknown_default {
                    self.agent_display_name(&agent)
                } else {
                    crate::bot_dialog::format_agent_model(
                        &self.agent_display_name(&agent),
                        &self.model_label(&agent, model.as_deref(), cx),
                    )
                };
                let effort_label = (!needs_choice
                    && !unknown_default
                    && !self.model_efforts(&agent, model.as_deref(), cx).is_empty())
                    .then(|| crate::model_picker::effort_label(effort.as_deref()));
                BotModelState::Ready {
                    agent: icon_agent,
                    label,
                    effort: effort_label,
                    running,
                }
            }
        }
    }

    fn composer_selection(&self, thread: Option<&Thread>) -> (Option<String>, Option<String>, Option<String>) {
        match thread {
            Some(t) if t.is_bot_chat() => {
                let detected = self.agents.as_ref().and_then(|r| r.as_deref().ok());
                let state = self.s();
                let enabled = state.store.enabled_agents_for(t.machine.as_deref());
                private_chat_selection(t, detected, enabled, state.store.agent.as_deref())
            }
            Some(t) => (Some(t.agent.clone()), t.model.clone(), t.effort.clone()),
            None => (self.agent.clone(), self.model.clone(), self.effort.clone()),
        }
    }

    fn set_picker_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_open = open;
        if open {
            self.picker_runner = None;
            let runners = self.runner_devices();
            let has_remote_runners = runners.len() > 1;
            self.picker.update(cx, |picker, cx| picker.set_runner_devices(runners, cx));
            let (agent, model, effort) = self.composer_selection(self.active_thread().as_deref());
            if let Some(agent) = agent {
                self.picker.update(cx, |picker, cx| picker.open(agent, model, effort, window, cx));
            } else if has_remote_runners {
                self.picker.update(cx, |picker, cx| picker.open(String::new(), None, None, window, cx));
            } else {
                self.picker_open = false;
            }
        } else {
            let was_previewing = self.picker_runner.take().is_some();
            if was_previewing {
                self.sync_machine(cx);
            }
            self.focus_composer(window, cx);
        }
        cx.notify();
    }

    fn set_composer_menu_open(&mut self, id: &'static str, open: bool, cx: &mut Context<Self>) {
        let changed = if open {
            self.open_composer_menus.insert(id)
        } else {
            self.open_composer_menus.remove(id)
        };
        if changed {
            cx.notify();
        }
    }

    /// Whether a floating popover or dropdown in the conversation pane is open
    /// and could overlap a native WebView in the side panel.
    pub(crate) fn has_webview_overlay(&self, cx: &App) -> bool {
        let thread = self.active_thread();
        let group = thread.as_deref().filter(|t| t.is_group_chat());
        let picked_bot = thread.is_none().then(|| self.active_picked_bot()).flatten();
        let is_bot_composer = thread.as_deref().is_some_and(|t| t.is_bot_chat() || t.is_group_chat());
        let show_agent_controls = !is_bot_composer && picked_bot.is_none();
        let group_busy = group.is_some_and(|t| !self.hub.read(cx).group_busy(t.id).is_empty());
        let running = group_busy || thread.as_deref().is_some_and(|t| self.s().running.contains(&t.id));
        let choosing = thread.is_none();
        let (agent, _, _) = self.composer_selection(thread.as_deref());
        let model_picker_open = self.picker_open
            && show_agent_controls
            && !running
            && matches!(&self.agents, Some(Ok(_)))
            && agent.is_some();
        let project_picker_open = self.project_picker_open && choosing;
        let menu_open = self.open_composer_menus.iter().any(|&id| match id {
            "agents-error" => show_agent_controls && matches!(&self.agents, Some(Err(_))),
            "access-picker" => show_agent_controls,
            "workspace-picker" | "branch-picker" => choosing && picked_bot.is_none() && self.project_target(None).is_some(),
            _ => true,
        });
        model_picker_open || project_picker_open || menu_open
    }

    pub(crate) fn active_bot_access(&self) -> Option<String> {
        let thread = self.active_thread()?;
        thread.is_bot_chat().then(|| thread.access.clone())
    }

    pub(crate) fn set_access(&mut self, access: &str, cx: &mut Context<Self>) {
        if self.active_bot().is_some_and(|b| b.is_cloud()) {
            return;
        }
        let private_chat = self.active_thread().is_some_and(|thread| thread.is_bot_chat());
        if !private_chat {
            self.access = access.to_string();
            self.sm().store.access = access.to_string();
        }
        // The open thread changes too; agl keeps the conversation.
        if let Some(id) = self.active {
            if let Some(mut thread) = self.thread_mut(id) {
                thread.access = access.to_string();
            }
        }
        if private_chat {
            let bot_update = self.active_thread().and_then(|thread| {
                let bot = self.s().store.bot(thread.bot.as_deref()?)?.clone();
                Some((
                    bot.id,
                    crate::desktop_core::BotProfile {
                        name: bot.name,
                        avatar: bot.avatar,
                        description: bot.description,
                        instructions: None,
                        agent: None,
                        model: None,
                        effort: None,
                        access: Some(access.to_string()),
                    },
                ))
            });
            if let Some((bot_id, profile)) = bot_update {
                self.hub.update(cx, |hub, cx| {
                    let _ = hub.edit_bot_profile(&bot_id, profile, cx);
                });
            }
        }
        self.s().store.save();
        cx.notify();
    }

    /// Copy, time and token usage under a finished turn.
    fn render_turn_actions(&self, thread_id: u64, items: &[ChatItem], turn: &Turn, end: usize, cx: &mut Context<Self>) -> AnyElement {
        let ChatItem::TurnEnd { at, usage, .. } = items[end] else { return div().into_any_element() };
        let answer = turn.copyable_answer(items);
        if answer.is_none() && usage.is_none() {
            return div().into_any_element();
        }
        let (ix, text) = answer.unzip();
        self.render_reply_footer((thread_id, ix.unwrap_or(end)), text, at, Some((items, end)), cx)
    }

    fn render_reply_footer(
        &self,
        key: (u64, usize),
        answer: Option<String>,
        at: Option<u64>,
        source: Option<(&[ChatItem], usize)>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let usage = source.and_then(|(items, end)| match items.get(end) {
            Some(ChatItem::TurnEnd { usage: Some(usage), .. }) => Some((end, *usage, crate::threads::cache_miss(items, end))),
            _ => None,
        });
        let answer = answer.filter(|text| !text.trim().is_empty());
        let has_actions = usage.is_some() || answer.is_some();
        div()
            .mt(layout::SPACE_1)
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .text_size(TEXT)
            .text_color(theme.muted_foreground)
            .when(has_actions, |row| {
                row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_1)
                        .when_some(usage, |this, (end, usage, miss)| {
                            this.child(render_turn_usage(end, usage, miss, cx))
                        })
                        .when_some(answer, |this, text| {
                            let copied = self.copied == Some(key);
                            this.child(
                                Button::new(("copy-answer", key.1))
                                    .ghost()
                                    .size(layout::CONTROL)
                                    .w(layout::CONTROL)
                                    .h(layout::CONTROL)
                                    .p_0()
                                    .text_color(theme.muted_foreground)
                                    .app_icon(if copied { IconName::Check } else { IconName::Copy })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                                        this.copied = Some(key);
                                        cx.notify();
                                    }))
                                    .app_tooltip(t("Copy")),
                            )
                        }),
                )
            })
            .when_some(at, |this, at| this.child(clock_time(at)))
            .into_any_element()
    }

    fn toggle_group(&mut self, key: (u64, usize), open: bool, cx: &mut Context<Self>) {
        self.groups.insert(key, !open);
        cx.notify();
    }

    /// Items laid out with tool runs grouped. While `live`, the active tool
    /// run opens in tail mode so ongoing work stays visible without flooding
    /// the view, and folds automatically once the next message or thought starts.
    fn render_blocks(
        &self,
        thread_id: u64,
        chat_row: Option<usize>,
        items: &[ChatItem],
        ixs: &[usize],
        at_top: bool,
        live: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let blocks = group_items(items, ixs);
        let block_count = blocks.len();
        let live_tail_ix = live
            .then(|| ixs.iter().rev().copied().find(|&ix| !is_hidden(&items[ix])))
            .flatten();
        let is_step_block = |block: &Block| match block {
            Block::Group(_) => true,
            Block::Gallery(_) => false,
            Block::Single(ix) => is_step(&items[*ix]),
        };
        let mut previous_step: Option<bool> = None;
        let mut out = Vec::new();
        for (block_ix, block) in blocks.into_iter().enumerate() {
            let step = is_step_block(&block);
            let gap = match previous_step {
                None if at_top => px(0.),
                None => layout::SPACE_3,
                Some(prev) if prev && step => px(2.),
                Some(_) => layout::SPACE_4,
            };
            previous_step = Some(step);
            let element = match block {
                Block::Single(ix) => {
                    self.render_item_in_row(thread_id, chat_row, ix, &items[ix], live_tail_ix == Some(ix), cx)
                }
                Block::Gallery(ixs) => self.render_gallery(thread_id, items, &ixs, cx),
                Block::Group(ixs) => {
                    let key = (thread_id, ixs[0]);
                    let has_running = ixs.iter().any(|&ix| {
                        matches!(&items[ix], ChatItem::Tool { status: ToolStatus::Running, .. })
                    });
                    let active_live = live && (block_ix + 1 == block_count || has_running);
                    let user_choice = self.groups.get(&key).copied();
                    let open = user_choice.unwrap_or(active_live);
                    let auto_tail = open && user_choice.is_none() && active_live;
                    self.render_group(thread_id, items, ixs, open, auto_tail, cx)
                }
            };
            out.push(div().mt(gap).child(element).into_any_element());
        }
        out
    }

    /// Images generated in a row: one heading, the pictures side by side,
    /// wrapping when the panel is narrow. A click opens one full size.
    fn render_gallery(&self, thread_id: u64, items: &[ChatItem], ixs: &[usize], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (machine, _) = self.thread_location(thread_id);
        let images: Vec<PathBuf> = ixs.iter().flat_map(|&ix| generated_images(&items[ix])).collect();
        let resolved = self.resolve_attachment_items(&images, machine.as_deref(), cx);
        let label = match images.len() {
            1 => t("Generated image").to_string(),
            n => tf("Generated {n} images", &[("n", n.to_string())]),
        };
        div()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .h(layout::CONTROL)
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(IconName::Image).size(ICON))
                    .child(label),
            )
            .child(render_attachment_items(
                "gallery-image",
                ixs[0],
                &resolved,
                false,
                (380., 300.),
                machine,
                cx.entity().downgrade(),
                &theme,
            ))
            .into_any_element()
    }

    /// A run of tool calls folded into one line, Codex-style.
    fn render_group(
        &self,
        thread_id: u64,
        items: &[ChatItem],
        ixs: Vec<usize>,
        open: bool,
        auto_tail: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        const LIVE_GROUP_TAIL: usize = 6;
        let theme = cx.theme().clone();
        let (summary, failed, icon) = summarize_group(items, &ixs);
        let running = ixs.iter().any(|&ix| {
            matches!(&items[ix], ChatItem::Tool { status: ToolStatus::Running, .. })
        });
        let key = (thread_id, ixs[0]);
        let visible: Vec<usize> = ixs
            .iter()
            .copied()
            .filter(|&ix| !is_hidden(&items[ix]))
            .collect();
        let (hidden_earlier, shown_ixs): (usize, Vec<usize>) =
            if open && auto_tail && visible.len() > LIVE_GROUP_TAIL {
                let tail_start = visible.len() - LIVE_GROUP_TAIL;
                let shown: Vec<usize> = visible
                    .iter()
                    .enumerate()
                    .filter(|&(pos, &ix)| {
                        pos >= tail_start
                            || matches!(&items[ix], ChatItem::Tool { status: ToolStatus::Running, .. })
                    })
                    .map(|(_, &ix)| ix)
                    .collect();
                (visible.len().saturating_sub(shown.len()), shown)
            } else if open {
                (0, visible)
            } else {
                (0, Vec::new())
            };
        let mut children: Vec<AnyElement> = Vec::with_capacity(shown_ixs.len() + usize::from(hidden_earlier > 0));
        if hidden_earlier > 0 {
            let label = if hidden_earlier == 1 {
                t("Show 1 earlier step").to_string()
            } else {
                tf("Show {n} earlier steps", &[("n", hidden_earlier.to_string())])
            };
            children.push(
                div()
                    .id(("tool-group-earlier", ixs[0]))
                    .h(layout::CONTROL)
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground.opacity(0.75))
                    .cursor_pointer()
                    .hover(|this| this.text_color(theme.foreground))
                    .child(Icon::new(IconName::ChevronRight).size(ICON).flex_none())
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.groups.insert(key, true);
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        }
        children.extend(
            shown_ixs
                .into_iter()
                .map(|ix| self.render_item(thread_id, ix, &items[ix], false, cx)),
        );
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(("tool-group", ixs[0]))
                    .h(layout::CONTROL)
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .text_size(TEXT)
                    .text_color(theme.foreground)
                    .cursor_pointer()
                    .child(Icon::new(icon).size(ICON).flex_none().text_color(theme.muted_foreground))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(summary),
                    )
                    .when(failed > 0, |this| {
                        this.child(
                            div()
                                .flex_none()
                                .text_color(theme.danger)
                                .child(tf("· {n} failed", &[("n", failed.to_string())])),
                        )
                    })
                    .when(running, |this| this.child(Spinner::new().with_size(crate::style::size::icon_pixels(cx))))
                    .child(
                        Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight })
                            .size(ICON)
                            .flex_none()
                            .text_color(theme.muted_foreground.opacity(0.6)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(key, open, cx))),
            )
            .when(open, |this| {
                this.child(div().flex().flex_col().gap(px(2.)).children(children))
            })
            .into_any_element()
    }

    fn toggle_expanded(&mut self, key: (u64, usize), cx: &mut Context<Self>) {
        if !self.expanded.remove(&key) {
            self.expanded.insert(key);
            // Expanding a thinking/tool block while a turn is actively streaming
            // should keep the reader anchored on what they just opened instead
            // of snapping back to the tail on the next token.
            if self.s().running.contains(&key.0) {
                self.chat_list.pause_following_tail();
                self.follow = false;
            }
        }
        cx.notify();
    }

    // ---- Sidebar ------------------------------------------------------------

    fn set_settled(&mut self, id: u64, settled: bool, cx: &mut Context<Self>) {
        if let Some(mut thread) = self.thread_mut(id) {
            thread.mark_settled(settled, now_secs());
        }
        if settled {
            for set in &mut self.sm().store.tabs {
                set.retain_threads(|t| t != id);
            }
            if self.active == Some(id) {
                let current = self.tab_set_mut().current();
                self.active = current;
                self.sync_machine(cx);
            }
        }
        self.s().store.save();
        cx.notify();
    }

    /// Context tokens of an idle Claude thread whose prompt cache has expired
    /// and that should offer Compact-before-send, if idle compaction is on.
    fn resume_compaction_tokens(&self, thread: &Thread, running: bool) -> Option<u64> {
        if running
            || thread.is_bot_space()
            || self.s().store.idle_compaction == crate::threads::IdleCompaction::Off
            || !thread.supports_compaction()
        {
            return None;
        }
        thread.stale_large_context(now_secs())
    }

    // ---- Settings -------------------------------------------------------------

    pub fn auto_archive_days(&self) -> Option<u16> {
        self.s().store.auto_archive_days
    }

    pub fn set_auto_archive_days(&mut self, days: Option<u16>, cx: &mut Context<Self>) {
        self.sm().store.auto_archive_days = days;
        self.s().store.save();
        cx.notify();
    }

    pub fn idle_compaction(&self) -> crate::threads::IdleCompaction {
        self.s().store.idle_compaction
    }

    pub fn set_idle_compaction(&mut self, mode: crate::threads::IdleCompaction, cx: &mut Context<Self>) {
        self.sm().store.idle_compaction = mode;
        self.s().store.save();
        cx.notify();
    }

    /// Installed and known agents, once detected.
    pub fn agents(&self) -> Option<&[AgentInfo]> {
        match &self.agents {
            Some(Ok(agents)) => Some(agents),
            _ => None,
        }
    }

    /// The interface language: `None` follows the system.
    pub fn language_preference(&self) -> Option<crate::i18n::Language> {
        crate::i18n::preference_from_setting(self.s().store.language.clone())
    }

    pub fn set_language(&mut self, preference: Option<crate::i18n::Language>, cx: &mut Context<Self>) {
        self.sm().store.language = crate::i18n::preference_to_setting(preference);
        self.s().store.save();
        crate::i18n::apply(preference);
        crate::set_app_menus(cx);
        cx.refresh_windows();
        cx.notify();
    }

    /// The theme this window shows: its workspace's, else the app's.
    pub fn theme_choice(&self) -> String {
        let s = self.s();
        self.workspace
            .as_ref()
            .and_then(|id| s.store.workspace_themes.get(id).cloned())
            .or_else(|| s.store.theme.clone())
            .unwrap_or_else(|| "system".into())
    }

    /// Give this window's workspace `theme`. It is also what workspaces
    /// without one start with from now on; those other windows show keep
    /// what they show.
    pub fn set_theme(&mut self, theme: String, window: &mut Window, cx: &mut Context<Self>) {
        {
            let mut s = self.sm();
            let current = s.store.theme.clone().unwrap_or_else(|| "system".into());
            let shown: Vec<String> = s.views.values().filter_map(|v| v.workspace.clone()).collect();
            for id in shown {
                s.store.workspace_themes.entry(id).or_insert_with(|| current.clone());
            }
            if let Some(id) = self.workspace.clone() {
                s.store.workspace_themes.insert(id, theme.clone());
            }
            s.store.theme = Some(theme.clone());
            s.store.save();
        }
        crate::style::set_choice(theme, window, cx);
        cx.notify();
    }

    pub fn set_typography(&mut self, value: crate::style::Typography, cx: &mut Context<Self>) {
        self.sm().store.typography = value.clone();
        self.s().store.save();
        crate::style::set_typography(value, cx);
    }

    /// Open the dialog that makes a project, or renames `renaming`.
    pub(crate) fn open_project_dialog(&mut self, renaming: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        // A project is made on the workspace's device: another device is
        // another workspace.
        let device = self.machine.clone();
        let creating = renaming.is_none();
        let renaming = renaming.map(|project| {
            let name = project_label(&project);
            let icon = self.project_icon(&project);
            (project, name, icon)
        });
        let dialog = cx.new(|cx| ProjectDialog::new(device, renaming, window, cx));
        let subscription = cx.subscribe_in(&dialog, window, Self::on_project_dialog);
        self.project_dialog = Some((dialog.clone(), subscription));
        let content = dialog.clone();
        window.open_dialog(cx, move |popup, _, _| {
            popup
                .w(px(crate::project_dialog::WIDTH))
                // In the middle of the window, however tall it grows as a
                // folder is picked.
                .centered()
                .title(t(if creating { "Create project" } else { "Edit project" }))
                // Enter belongs to the name being typed, which submits itself.
                .on_ok(|_, _, _| false)
                .child(content.clone())
        });
        // The dialog takes focus as it opens; hand it to the name after.
        window.defer(cx, move |window, cx| dialog.update(cx, |dialog, cx| dialog.focus(window, cx)));
    }

    fn on_project_dialog(
        &mut self,
        _: &Entity<ProjectDialog>,
        event: &ProjectDialogEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.close_dialog(cx);
        self.project_dialog = None;
        match event {
            ProjectDialogEvent::Cancel => {}
            ProjectDialogEvent::Rename { project, name, icon } => {
                let workspace = self.workspace.clone();
                if let Some(ws) = self.sm().store.workspaces.iter_mut().find(|ws| Some(&ws.id) == workspace.as_ref()) {
                    if let Some(icon) = icon {
                        ws.project_icons.insert(project.clone(), icon.clone());
                    } else {
                        ws.project_icons.remove(project);
                    }
                }
                self.name_project(workspace, project, name, cx);
                self.s().store.save();
                cx.refresh_windows();
            }
            ProjectDialogEvent::Create { name, device, folder } => {
                self.add_project(device.clone(), folder.clone(), name.clone(), window, cx);
            }
        }
    }

    /// Ask before taking `project` off the list.
    fn confirm_remove_project(&mut self, project: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let message = tf("Remove “{name}”?", &[("name", project_label(&project))]);
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            Some(t("The folder and its conversations are kept. Add the folder again to restore it to the project list.")),
            &[PromptButton::cancel(t("Cancel")), PromptButton::ok(t("Remove"))],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(1) {
                this.update(cx, |this, cx| this.remove_project(workspace, &project, cx)).ok();
            }
        })
        .detach();
    }

    /// Take `project` off the list of the workspace shown. Nothing of it is
    /// deleted.
    fn remove_project(&mut self, workspace: Option<String>, project: &PathBuf, cx: &mut Context<Self>) {
        let Some(ws) = self.sm().store.workspaces.iter_mut().find(|w| Some(&w.id) == workspace.as_ref()).map(|ws| {
            ws.remove_project(project);
            ws.clone()
        }) else {
            return;
        };
        if self.workspace == workspace {
            self.expanded_projects.remove(project);
            if self.shown_project == ProjectSelection::Project(project.clone()) {
                self.shown_project = ProjectSelection::All;
            }
        }
        match ws.device.clone() {
            None => {
                self.sm().store.projects.retain(|p| p != project);
                // The next new thread works in no project, not in this one.
                if self.workspace == workspace && self.project.as_ref() == Some(project) {
                    cx.emit(AgentPanelEvent::SwitchProject(None));
                }
            }
            // One on another device is that device's record.
            Some(machine) => {
                if self.s().store.remote_dirs.get(&machine) == Some(project) {
                    self.sm().store.remote_dirs.remove(&machine);
                }
                let put = crate::sync::put_workspace(machine, ws);
                cx.background_executor()
                    .spawn(async move {
                        if let Err(err) = put.await {
                            eprintln!("codeany: removing the project on its device failed: {err:#}");
                        }
                    })
                    .detach();
            }
        }
        self.s().store.save();
        cx.refresh_windows();
        cx.notify();
    }

    /// Call `project` `name` in workspace `id`; its folder's own name is no
    /// name to keep. A workspace on another device is told.
    fn name_project(&mut self, id: Option<String>, project: &PathBuf, name: &str, cx: &mut Context<Self>) {
        let Some(ws) = self.sm().store.workspaces.iter_mut().find(|w| Some(&w.id) == id.as_ref()).map(|ws| {
            ws.add_project(project);
            if name == crate::threads::folder_label(project) {
                ws.project_names.remove(project);
            } else {
                ws.project_names.insert(project.clone(), name.to_string());
            }
            ws.clone()
        }) else {
            return;
        };
        // One on another device is that device's record.
        if let Some(machine) = ws.device.clone() {
            let put = crate::sync::put_workspace(machine, ws);
            cx.background_executor()
                .spawn(async move {
                    if let Err(err) = put.await {
                        eprintln!("codeany: naming the project on its device failed: {err:#}");
                    }
                })
                .detach();
        }
    }

    /// A project called `name` in `dir` on `device` (`None`: this one): it
    /// joins the workspace shown, whose device it is on, and a new thread
    /// starts in it.
    fn add_project(&mut self, device: Option<String>, dir: PathBuf, name: String, window: &mut Window, cx: &mut Context<Self>) {
        // The dialog offers the workspace's device only; one that switched
        // workspace while it was up has no business with the folder.
        if device != self.machine {
            return;
        }
        let id = self.workspace.clone();
        self.name_project(id, &dir, &name, cx);
        self.s().store.save();
        self.set_sidebar_tab(SidebarTab::Projects, cx);
        self.reveal_added_projects(std::slice::from_ref(&dir));
        self.expanded_projects.insert(dir.clone());
        self.new_thread_in_project(Some(dir), window, cx);
        cx.refresh_windows();
        cx.notify();
    }

    /// Add one or more local folders dropped onto the sidebar's Projects area.
    fn add_dropped_projects(&mut self, paths: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        // External OS paths only belong to this local machine.
        if self.machine.is_some() {
            return;
        }
        let dirs = droppable_project_dirs(paths);
        if dirs.is_empty() {
            return;
        }
        let id = self.workspace.clone();
        {
            let mut s = self.sm();
            // Insert in reverse to preserve drop order within each group.
            for dir in dirs.iter().rev() {
                if let Some(ws) = s.store.workspaces.iter_mut().find(|w| Some(&w.id) == id.as_ref()) {
                    ws.add_project(dir);
                }
                s.store.projects.retain(|p| p != dir);
                s.store.projects.insert(0, dir.clone());
            }
        }
        for dir in &dirs {
            self.expanded_projects.insert(dir.clone());
        }
        self.collapsed_sections.remove(&SidebarTab::Projects);
        if self.shown_project != ProjectSelection::All {
            self.shown_project = ProjectSelection::All;
        }
        self.reveal_added_projects(&dirs);
        self.s().store.save();
        self.set_sidebar_tab(SidebarTab::Projects, cx);
        if let Some(first) = dirs.first().cloned() {
            self.new_thread_in_project(Some(first), window, cx);
        }
        cx.refresh_windows();
        cx.notify();
    }

    fn reveal_added_projects(&mut self, dirs: &[PathBuf]) {
        if !self.all_projects && self.shown_project == ProjectSelection::All {
            let (ordered, _) = self.ordered_sidebar_projects_with(&self.s());
            self.all_projects = ordered.iter().skip(SIDEBAR_PROJECT_LIMIT).any(|p| dirs.contains(p));
        }
    }

    /// Sidebar order and number of projects with visible threads, before
    /// filtering to a single project or applying the display limit.
    fn ordered_sidebar_projects_with(&self, shared: &Shared) -> (Vec<PathBuf>, usize) {
        let mut latest_activity: HashMap<PathBuf, u64> = HashMap::new();
        for t in shared.store.threads.iter().filter(|t| {
            !t.settled
                && !t.is_bot_space()
                && shared.is_visible_thread(t)
                && self.in_active_workspace(t)
        }) {
            if let Some(project) = &t.project {
                let entry = latest_activity.entry(project.clone()).or_insert(0);
                *entry = (*entry).max(t.updated_at);
            }
        }
        let mut projects: Vec<PathBuf> = shared
            .store
            .workspaces
            .iter()
            .find(|w| Some(&w.id) == self.workspace.as_ref())
            .map(|w| w.projects.clone())
            .unwrap_or_default();
        let mut extra: Vec<PathBuf> = latest_activity
            .keys()
            .filter(|p| !projects.contains(p))
            .cloned()
            .collect();
        extra.sort();
        projects.extend(extra);
        if let Some(ws) = shared
            .store
            .workspaces
            .iter()
            .find(|w| Some(&w.id) == self.workspace.as_ref())
        {
            projects.retain(|p| !ws.removed(p));
        }
        // Establish the order within each group. The path breaks ties.
        match shared.store.project_sort {
            crate::threads::ProjectSort::Added => {}
            crate::threads::ProjectSort::Name => projects.sort_by(|a, b| {
                project_label(a)
                    .to_lowercase()
                    .cmp(&project_label(b).to_lowercase())
                    .then_with(|| a.cmp(b))
            }),
            crate::threads::ProjectSort::Recent => projects.sort_by(|a, b| {
                let rank = |p: &PathBuf| {
                    std::cmp::Reverse(
                        latest_activity
                            .get(p)
                            .copied()
                            .unwrap_or(0)
                            .max(u64::from(shared.store.projects.contains(p))),
                    )
                };
                rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
            }),
        }
        let with_threads = prioritize_projects_with_threads(&mut projects, &latest_activity);
        (projects, with_threads)
    }

    fn persist_project_order(&mut self, cx: &mut Context<Self>) {
        if !self.project_order_dirty {
            return;
        }
        self.project_order_dirty = false;
        let remote_ws = self
            .s()
            .store
            .workspaces
            .iter()
            .find(|w| Some(&w.id) == self.workspace.as_ref())
            .and_then(|ws| ws.device.clone().map(|machine| (machine, ws.clone())));
        self.s().store.save();
        if let Some((machine, ws)) = remote_ws {
            let put = crate::sync::put_workspace(machine, ws);
            cx.background_executor()
                .spawn(async move {
                    if let Err(err) = put.await {
                        eprintln!("codeany: reordering projects on its device failed: {err:#}");
                    }
                })
                .detach();
        }
    }

    fn clear_stale_project_drag(&mut self, cx: &mut Context<Self>) {
        if !cx.has_active_drag() {
            self.dragging_project = None;
            self.persist_project_order(cx);
        }
    }

    fn reorder_project_at(&mut self, project: &PathBuf, pointer: Point<Pixels>, cx: &mut Context<Self>) {
        self.dragging_project = Some(project.clone());
        let (ordered, with_threads) = self.ordered_sidebar_projects_with(&self.s());
        let Some(current_ix) = ordered.iter().position(|p| p == project) else {
            return;
        };
        let bounds_map = self.project_bounds.borrow();
        let mut target_ix = current_ix;
        for (ix, path) in ordered.iter().enumerate() {
            // Only persist moves within the dragged project's group.
            if ix == current_ix || (ix < with_threads) != (current_ix < with_threads) {
                continue;
            }
            let Some(bounds) = bounds_map.get(path) else {
                continue;
            };
            let mid = bounds.center().y;
            if ix > current_ix && pointer.y > mid + px(2.) {
                target_ix = ix;
            } else if ix < current_ix && pointer.y < mid - px(2.) {
                target_ix = ix;
                break;
            }
        }
        drop(bounds_map);

        if target_ix == current_ix {
            return;
        }
        let active_ws = self.workspace.clone();
        let moved = {
            let mut s = self.sm();
            let moved = s
                .store
                .workspaces
                .iter_mut()
                .find(|w| Some(&w.id) == active_ws.as_ref())
                .is_some_and(|ws| ws.move_project(&ordered, project, target_ix));
            if moved && s.store.project_sort != crate::threads::ProjectSort::Added {
                s.store.project_sort = crate::threads::ProjectSort::Added;
            }
            moved
        };
        if moved {
            self.project_order_dirty = true;
            cx.notify();
        }
    }

    fn finish_project_reorder(&mut self, cx: &mut Context<Self>) {
        let had_drag = self.dragging_project.take().is_some();
        let was_dirty = self.project_order_dirty;
        if was_dirty {
            self.persist_project_order(cx);
            cx.refresh_windows();
        }
        if had_drag || was_dirty {
            cx.notify();
        }
    }

    pub(crate) fn new_thread_in_project(&mut self, project: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if project.is_none() {
            self.no_project_expanded = true;
        }
        // Another device's project is a folder there: the new thread works
        // in it on that device; this window's project stays as it is.
        if let Some(machine) = self.machine.clone() {
            if let Some(dir) = &project {
                let active = self.workspace.clone();
                if let Some(ws) = self.sm().store.workspaces.iter_mut().find(|w| Some(&w.id) == active.as_ref()) {
                    ws.add_project(dir);
                }
            }
            match project {
                Some(dir) => self.sm().store.remote_dirs.insert(machine, dir),
                None => self.sm().store.remote_dirs.remove(&machine),
            };
            self.s().store.save();
            self.new_thread(window, cx);
            return;
        }
        if project != self.project {
            cx.emit(AgentPanelEvent::SwitchProject(project.clone()));
            self.project = project;
        }
        self.new_thread(window, cx);
    }

    /// A conversation with its current agent and trailing activity.
    /// Where a thread stands, for its dot in the sidebar.
    fn thread_status(&self, thread: &Thread) -> ThreadStatus {
        let running = self.s().running.contains(&thread.id);
        if self.s().paused_for_card.contains(&thread.id) {
            return ThreadStatus::NeedsYou;
        }
        // Only what happened since the last turn ended counts.
        let last_turn = thread
            .items
            .iter()
            .rposition(|item| matches!(item, ChatItem::TurnEnd { .. }) )
            .map_or(0, |ix| ix + 1);
        let recent = &thread.items[last_turn.min(thread.items.len())..];
        if running
            && recent.iter().any(|item| {
                matches!(
                    item,
                    ChatItem::Approval { decision: None, .. } | ChatItem::Question { resolved_by: None, .. }
                )
            })
        {
            return ThreadStatus::NeedsYou;
        }
        if running {
            return ThreadStatus::Working;
        }
        // The last thing said was an error, with no turn ended cleanly since.
        let send_failed = self.s().pending_prompts.get(&thread.id)
            .and_then(VecDeque::front)
            .is_some_and(|prompt| matches!(prompt.state, PromptState::Failed(_)));
        let turn_failed = thread
            .items
            .iter()
            .rev()
            .find(|item| !matches!(item, ChatItem::Plan(_) | ChatItem::TurnEnd { .. }))
            .is_some_and(|item| matches!(item, ChatItem::Error(_)));
        if send_failed || turn_failed {
            ThreadStatus::Failed
        } else if self.s().unread.contains(&thread.id) {
            ThreadStatus::Done
        } else {
            ThreadStatus::Idle
        }
    }

    fn render_thread_row(&self, thread: &Thread, indent: bool, flat: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = thread.id;
        let active = self.active == Some(id) && !self.is_terminal_tab_active();
        let menu_background = theme.sidebar.opacity(1.).blend(if active { theme.list_active } else { theme.list_hover });
        let running = self.s().running.contains(&id);
        let background = !running && self.s().has_running_task(id);
        let settled = thread.settled;
        let open = self.is_open_in_tab(thread);
        let icon_size = crate::style::size::icon_pixels(cx);
        let avatar_width = avatar_size(cx);
        let agent_icon_offset = px(-4.);
        let first_line = div()
            .h(if flat { avatar_width.max(layout::SIDEBAR_ROW - px(6.)) } else { layout::SIDEBAR_ROW })
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            // The status dot sits under the project's avatar, so the
            // thread itself reads as indented beneath the project.
            .child(
                div()
                    .w(avatar_width)
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(render_status_dot(self.thread_status(thread), id, cx)),
            )
            .child(
                div()
                    .flex_none()
                    // Closer to the dot than the row's gap, so the two read as a pair.
                    .ml(agent_icon_offset)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(agent_icon(&thread.agent, icon_size, cx)),
            )
            .child(
                div().flex_1().min_w_0().truncate()
                    .text_color(if active || open { theme.foreground } else { theme.foreground.opacity(0.8) })
                    .when(open, |this| this.font_weight(FontWeight::MEDIUM))
                    .child(display_title(&thread.title)),
            )
            // A scheduled task started it, not someone typing.
            .when(thread.task.is_some(), |this| {
                this.child(Icon::new(IconName::CalendarClock).size(ICON).flex_none().text_color(theme.muted_foreground))
            })
            // The sidebar shows one device at a time; only a thread from
            // another one (in a tab, say) names its device.
            .when_some(thread.machine.as_deref().filter(|m| self.machine.as_deref() != Some(*m)), |this, machine| {
                let name = self.machine_name(machine, thread.machine_name.as_deref());
                this.child(
                    div().flex_none().max_w(px(90.)).overflow_hidden().text_ellipsis().whitespace_nowrap()
                        .flex().items_center().gap(px(3.))
                        .text_size(TEXT).text_color(theme.muted_foreground)
                        .child(Icon::new(IconName::Monitor).size(ICON))
                        .child(name),
                )
            })
            // On hover the menu takes the place of the time or activity indicator.
            .child(
                div()
                    .flex_none()
                    .relative()
                    .group_hover("thread", |this| this.min_w(layout::CONTROL))
                    .h_full()
                    .flex()
                    .items_center()
                    .when(flat && !running && !background, |this| {
                        this.child(div().group_hover("thread", |this| this.invisible())
                            .text_size(rems(0.875)).text_color(theme.muted_foreground)
                            .child(crate::threads::relative_time(thread.updated_at)))
                    })
                    .when(running, |this| {
                        this.child(div().group_hover("thread", |this| this.invisible()).child(render_working(cx)))
                    })
                    .when(background, |this| {
                        this.child(div().group_hover("thread", |this| this.invisible()).child(render_background(cx)))
                    })
                    .child({
                        let panel = cx.entity().downgrade();
                        div()
                            .id(("thread-actions", id))
                            .absolute()
                            // Under the section's icons: indented rows pad
                            // their end more than the header does.
                            .right(if indent { layout::SIDEBAR_ROW_INSET - layout::SPACE_3 } else { px(0.) })
                            .top_0()
                            .h_full()
                            .flex()
                            .items_center()
                            .invisible()
                            .group_hover("thread", |this| this.visible())
                            .child(
                                crate::style::chrome_button("thread-menu")
                                    .custom(
                                        gpui_kit::component::button::ButtonCustomVariant::new(cx)
                                            .color(menu_background)
                                            .hover(menu_background)
                                            .active(menu_background)
                                            .foreground(theme.muted_foreground)
                                            .shadow(false),
                                    )
                                    .child(Icon::new(IconName::Ellipsis).size(ICON))
                                    .text_color(theme.muted_foreground)
                                    .on_click(|_, _, cx| cx.stop_propagation())
                                    .dropdown_menu(thread_menu(panel, id, settled)),
                            )
                    }),
            );

        div()
            .id((if indent { "project-thread" } else { "thread" }, id))
            .group("thread")
            .flex_none()
            .px(layout::SIDEBAR_ROW_INSET)
            .flex()
            .flex_col()
            .rounded(px(10.))
            .cursor_pointer()
            .text_size(TEXT)
            .when(active, |this| this.bg(theme.list_active))
            .when(!active, |this| this.hover(|this| this.bg(theme.list_hover)))
            .when(indent, |this| this.pr(layout::SPACE_3))
            .when(flat, |this| this.py(px(3.)))
            .child(first_line)
            .when(flat, |this| {
                let name: SharedString = match thread.project.as_ref() {
                    Some(path) => project_label(path).into(),
                    None => t("No project").into(),
                };
                let action_size = px(20.);
                this.child(
                    div()
                        .id(("flat-thread-project", id))
                        .group("project")
                        .min_h(action_size)
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_2)
                        .pl(avatar_width + icon_size + layout::SPACE_2 * 2. + agent_icon_offset)
                        .child(div().flex_1().min_w_0().truncate().text_size(rems(0.875))
                            .text_color(theme.muted_foreground).child(name))
                        .child(
                            div().id("flat-project-actions")
                                .w_0()
                                .h(action_size)
                                .flex_none()
                                .overflow_hidden()
                                .group_hover("project", |this| this.w(action_size))
                                .child(match thread.project.as_ref() {
                                    Some(path) => Self::project_actions(path, action_size, false, cx),
                                    None => Self::no_project_actions(action_size, cx),
                                }),
                        ),
                )
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.select_thread(id, window, cx);
            }))
            .context_menu(thread_menu(cx.entity().downgrade(), id, settled))
            .into_any_element()
    }

    fn project_actions(project: &PathBuf, size: Pixels, show_menu: bool, cx: &mut Context<Self>) -> AnyElement {
        let color = cx.theme().muted_foreground;
        let button = |id, icon| {
            crate::style::chrome_button(id)
                .size(size)
                .w(size)
                .h(size)
                .child(Icon::new(icon).size(ICON).text_color(color))
        };
        let new_thread_path = project.clone();
        div().flex().items_center()
            .when(show_menu, |this| this.child(
                button("project-menu", IconName::Ellipsis)
                    .accessibility_label(t("Project options"))
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .dropdown_menu(project_menu(cx.entity().downgrade(), project.clone())),
            ))
            .child(
                button("new-project-thread", IconName::SquarePen)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.new_thread_in_project(Some(new_thread_path.clone()), window, cx);
                    }))
                    .app_tooltip(t("New Thread")),
            )
            .into_any_element()
    }

    fn no_project_actions(size: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let color = cx.theme().muted_foreground;
        crate::style::chrome_button("new-no-project-thread")
            .size(size)
            .w(size)
            .h(size)
            .child(Icon::new(IconName::SquarePen).size(ICON).text_color(color))
            .accessibility_label(t("New Thread"))
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.new_thread_in_project(None, window, cx);
            }))
            .app_tooltip(t("New Thread"))
            .into_any_element()
    }

    fn project_icon(&self, project: &std::path::Path) -> Option<crate::threads::ProjectIcon> {
        self.s().store.workspaces.iter().find(|ws| Some(&ws.id) == self.workspace.as_ref())?
            .project_icons.get(project).cloned()
    }

    fn render_project_filter(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let filtering = self.shown_project != ProjectSelection::All;
        let filter = self.project_filter.clone();
        Popover::new("project-filter")
            .anchor(Anchor::TopRight)
            .open(self.project_filter_open)
            .on_open_change(cx.listener(|this, open: &bool, window, cx| {
                this.project_filter_open = *open;
                if *open {
                    let projects = this.device_projects();
                    let icons = this.s().store.workspaces.iter().find(|ws| Some(&ws.id) == this.workspace.as_ref())
                        .map(|ws| ws.project_icons.clone()).unwrap_or_default();
                    let (shown, sort) = (this.shown_project.clone(), this.s().store.project_sort);
                    let flat = this.s().store.flat_project_threads;
                    this.project_filter.update(cx, |filter, cx| filter.open(projects, icons, shown, sort, flat, window, cx));
                }
                cx.notify();
            }))
            .p_0()
            .trigger(
                crate::style::chrome_button("project-filter-button")
                    .child(Icon::new(IconName::ListFilter).size(ICON))
                    // Showing one project: say so.
                    .text_color(if filtering { theme.primary } else { theme.muted_foreground })
                    .accessibility_label(t("Filter projects")),
            )
            .content(move |_, _, _| filter.clone())
    }

    /// The projects of the device the sidebar shows, most recently active
    /// first: this one's opened folders, another's last picked folder, and
    /// the folders their threads work in.
    pub(crate) fn device_projects(&self) -> Vec<PathBuf> {
        let mut projects: Vec<PathBuf> = self.s().store.workspaces.iter().find(|w| Some(&w.id) == self.workspace.as_ref()).map(|w| w.projects.clone()).unwrap_or_default();
        let mut latest: HashMap<PathBuf, u64> = HashMap::new();
        let shared = self.shared.clone();
        let shared = shared.borrow();
        for thread in shared
            .store
            .threads
            .iter()
            .filter(|t| !t.settled && !t.is_bot_space() && shared.is_visible_thread(t) && self.in_active_workspace(t))
        {
            if let Some(project) = &thread.project {
                let at = latest.entry(project.clone()).or_default();
                *at = (*at).max(thread.updated_at);
                if !projects.contains(project) {
                    projects.push(project.clone());
                }
            }
        }
        // Not the ones removed from the list, whatever threads worked there.
        if let Some(ws) = shared.store.workspaces.iter().find(|w| Some(&w.id) == self.workspace.as_ref()) {
            projects.retain(|p| !ws.removed(p));
        }
        projects.sort_by_key(|p| std::cmp::Reverse(latest.get(p).copied().unwrap_or(0)));
        projects
    }

    /// Whether `thread` is in the workspace the window shows.
    fn in_active_workspace(&self, thread: &Thread) -> bool {
        let active = self.workspace.as_ref();
        active.is_some() && self.s().store.workspace_of(thread).map(|w| &w.id) == active
    }

    /// The other devices a workspace can live on, for the workspace menu.
    fn menu_devices(&self) -> Vec<MenuDevice> {
        let hosts = self.s().hosts.clone();
        let mut devices: Vec<MenuDevice> = hosts
            .iter()
            .map(|h| MenuDevice { id: h.id.clone(), name: h.name.clone(), online: self.machine_online(&h.id) })
            .collect();
        for w in &self.s().store.workspaces {
            if let Some(id) = &w.device {
                if !devices.iter().any(|d| &d.id == id) {
                    let name = self.machine_name(id, w.device_name.as_deref());
                    devices.push(MenuDevice { id: id.clone(), name, online: self.machine_online(id) });
                }
            }
        }
        devices
    }

    /// This window's workspace was deleted: show one no window shows, or
    /// close the window when every other is shown already.
    fn leave_gone_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let gone = self.workspace.as_ref().is_some_and(|id| !self.s().store.workspaces.iter().any(|w| &w.id == id));
        if !gone {
            return;
        }
        let next = self.s().free_workspace();
        match next {
            Some(id) => self.activate_workspace(id, window, cx),
            None => window.remove_window(),
        }
    }

    fn activate_workspace(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        // A workspace shows in one window at a time: go to the one showing it.
        if self.workspace.as_deref() != Some(id.as_str()) && self.hand_off(&id, |_, _, _| {}, cx) {
            return;
        }
        let Some(ws) = self.s().store.workspaces.iter().find(|w| w.id == id).cloned() else { return };
        self.workspace = Some(id);
        self.shown_project = ProjectSelection::All;
        self.set_machine(ws.device.clone(), cx);
        self.remember_workspace();
        self.report();
        // Each workspace keeps its own tabs, of its own threads only (a
        // thread's workspace can change as devices sync): show the one last
        // active there.
        self.tab_set_mut();
        self.sm().store.drop_foreign_tabs();
        let current_item = self.tab_set_mut().current_item().cloned();
        match current_item {
            Some(TabItem::Terminal { terminal }) => {
                self.active = None;
                cx.emit(AgentPanelEvent::ActivateTerminalTab(terminal));
            }
            Some(TabItem::Thread(Some(id))) => {
                self.active = Some(id);
                if self.s().thread(id).is_some_and(|t| t.machine.is_some()) {
                    self.request_remote_thread(id, true);
                }
                if self.active_thread().is_some_and(|t| !self.in_active_workspace(&t)) {
                    self.new_thread(window, cx);
                }
            }
            Some(TabItem::Thread(None)) | None => {
                self.active = None;
            }
        }
        self.sync_machine(cx);
        self.pin_to_bottom(cx);
        self.s().store.save();
        cx.notify();
    }

    fn on_workspace_menu(
        &mut self,
        _: &Entity<WorkspaceMenu>,
        event: &WorkspaceMenuEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            WorkspaceMenuEvent::Activate(id) => {
                self.workspace_menu_open = false;
                self.activate_workspace(id.clone(), window, cx);
            }
            WorkspaceMenuEvent::OpenInNewWindow(id) => {
                self.workspace_menu_open = false;
                if !self.hand_off(id, |_, _, _| {}, cx) {
                    let id = id.clone();
                    cx.defer(move |cx| crate::workspace::open_main_window(None, Some(id), cx));
                }
                cx.notify();
            }
            WorkspaceMenuEvent::Create { title, icon, device } => {
                let id = self.create_workspace(title.clone(), icon.clone(), device.clone(), cx);
                self.workspace_menu_open = false;
                self.activate_workspace(id, window, cx);
            }
            WorkspaceMenuEvent::ManageWorkspaces => {
                self.workspace_menu_open = false;
                cx.emit(AgentPanelEvent::OpenWorkspaceSettings);
                cx.notify();
            }
        }
    }

    /// Every workspace this machine knows, its own and the ones mounted
    /// from other devices (Settings → Workspaces).
    pub(crate) fn workspaces(&self) -> Vec<crate::threads::Workspace> {
        self.s().store.workspaces.clone()
    }

    /// The workspace this window shows.
    pub(crate) fn workspace_id(&self) -> Option<String> {
        self.workspace.clone()
    }

    pub(crate) fn active_workspace(&self) -> Option<Ref<'_, crate::threads::Workspace>> {
        let id = self.workspace.as_deref()?;
        Ref::filter_map(self.s(), |s| s.store.workspaces.iter().find(|ws| ws.id == id)).ok()
    }

    /// How many conversations are in workspace `id`.
    pub(crate) fn workspace_thread_count(&self, id: &str) -> usize {
        let s = self.s();
        s.store
            .threads
            .iter()
            .filter(|t| s.is_visible_thread(t) && s.store.workspace_of(t).is_some_and(|w| w.id == id))
            .count()
    }

    /// Make a workspace, here or on another device (`device`: its id and
    /// name), which keeps the record of it; its id.
    pub(crate) fn create_workspace(
        &mut self,
        title: String,
        icon: Option<String>,
        device: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) -> String {
        let (device, device_name) = device.map_or((None, None), |(id, name)| (Some(id), Some(name)));
        let ws = crate::threads::Workspace::new(title, icon, device.clone(), device_name);
        // One on another device is that device's record.
        if let Some(machine) = device {
            let put = crate::sync::put_workspace(machine, ws.clone());
            cx.background_executor()
                .spawn(async move {
                    if let Err(err) = put.await {
                        eprintln!("codeany: creating the workspace on its device failed: {err:#}");
                    }
                })
                .detach();
        }
        let id = ws.id.clone();
        self.sm().store.workspaces.push(ws);
        self.s().store.save();
        cx.notify();
        id
    }

    /// Rename workspace `id` or change its icon, on its device too.
    pub(crate) fn edit_workspace(&mut self, id: &str, title: String, icon: Option<String>, cx: &mut Context<Self>) {
        if let Some(ws) = self.sm().store.workspaces.iter_mut().find(|w| w.id == id) {
            ws.title = title;
            ws.icon = icon;
            if let Some(machine) = ws.device.clone() {
                let put = crate::sync::put_workspace(machine, ws.clone());
                cx.background_executor().spawn(async move { put.await.ok() }).detach();
            }
        }
        self.s().store.save();
        cx.notify();
    }


    /// Delete workspace `id`, on the device it lives on too; the windows
    /// showing it move on. Why not, when that device would not.
    pub(crate) fn delete_workspace(&mut self, id: &str, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let Some(ws) = self.s().store.workspaces.iter().find(|w| w.id == id).cloned() else { return Task::ready(Ok(())) };
        if !crate::threads::Workspace::deletable(&self.s().store.workspaces, id) {
            return Task::ready(Ok(()));
        }
        // Another device keeps the record: it is deleted there first, or the
        // next list of its workspaces would bring it right back.
        let Some(machine) = ws.device.clone().filter(|_| !ws.on_ssh_server()) else {
            self.hub.update(cx, |hub, cx| hub.delete_workspace(id, cx));
            cx.notify();
            return Task::ready(Ok(()));
        };
        let device = self.machine_name(&machine, ws.device_name.as_deref());
        let delete = crate::sync::delete_workspace(machine, ws.id.clone());
        let id = ws.id.clone();
        cx.spawn(async move |this, cx| {
            if let Err(err) = delete.await {
                let err = format!("{err:#}");
                return Err(if err.contains("unknown method") {
                    tf("CodeAny on {device} is too old to delete its workspaces from here: update it there first.", &[("device", device)])
                } else {
                    tf("Could not delete the workspace on {device}: {err}", &[("device", device), ("err", err)])
                });
            }
            this.update(cx, |this, cx| {
                this.hub.update(cx, |hub, cx| hub.delete_workspace(&id, cx));
                cx.notify();
            })
            .map_err(|_| "the app is closing".to_string())
        })
    }

    /// The workspace menu's button: the workspace shown, its device when it
    /// is another one.
    pub fn render_workspace_switcher(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let ws = self.active_workspace();
        let title = ws.as_ref().map(|w| w.title.clone()).unwrap_or_else(remote::this_name);
        let icon = ws.as_ref().and_then(|w| w.icon.clone());
        let menu = self.workspace_menu.clone();
        Popover::new("workspace-menu")
            .anchor(Anchor::TopLeft)
            .open(self.workspace_menu_open)
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.workspace_menu_open = *open;
                if *open {
                    crate::hub_view::prune(&mut this.sm(), cx);
                    let (workspaces, active, devices) = (this.s().store.workspaces.clone(), this.workspace.clone(), this.menu_devices());
                    let elsewhere: Vec<String> = this
                        .s()
                        .views
                        .iter()
                        .filter(|(panel, _)| **panel != this.entity_id.as_u64())
                        .filter_map(|(_, v)| v.workspace.clone())
                        .collect();
                    this.workspace_menu.update(cx, |menu, cx| menu.open(workspaces, active, elsewhere, devices, cx));
                }
                cx.notify();
            }))
            .p_0()
            .trigger(
                Button::new("workspace-switcher")
                    .ghost()
                    .w_full()
                    .h(layout::CONTROL)
                    .px(layout::SPACE_2)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_2)
                            .text_size(TEXT)
                            .child(crate::workspace_switcher::avatar(icon.as_deref(), &title, px(18.), cx))
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(title),
                            )
                            .child(div().flex_1())
                            .child(Icon::new(IconName::ChevronDown).size(ICON).text_color(theme.muted_foreground)),
                    ),
            )
            .content(move |_, _, _| menu.clone())
            .into_any_element()
    }

    pub(crate) fn active_workspace_id(&self) -> Option<String> {
        self.workspace.clone()
    }

    pub(crate) fn sidebar_tabs(&self) -> crate::threads::SidebarTabs {
        self.s().store.sidebar_tabs.normalized()
    }

    pub(crate) fn sidebar_layout(&self) -> crate::threads::SidebarLayout {
        self.s().store.sidebar_layout
    }

    pub(crate) fn sidebar_usage(&self) -> bool {
        self.s().store.sidebar_usage
    }

    pub(crate) fn set_sidebar_usage(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.s().store.sidebar_usage == enabled {
            return;
        }
        self.sm().store.sidebar_usage = enabled;
        self.s().store.save();
        cx.refresh_windows();
        cx.notify();
    }

    pub(crate) fn set_sidebar_layout(
        &mut self,
        layout: crate::threads::SidebarLayout,
        cx: &mut Context<Self>,
    ) {
        if self.s().store.sidebar_layout == layout {
            return;
        }
        self.sm().store.sidebar_layout = layout;
        self.s().store.save();
        cx.refresh_windows();
        cx.notify();
    }

    pub(crate) fn is_sidebar_tab_visible(&self, tab: SidebarTab) -> bool {
        let tabs = self.sidebar_tabs();
        match tab {
            SidebarTab::Projects => tabs.projects,
            SidebarTab::Bots => self.workspace_has_bots(),
            SidebarTab::Terminal => tabs.terminal,
        }
    }

    fn fallback_sidebar_tab(&self) -> SidebarTab {
        [SidebarTab::Projects, SidebarTab::Bots, SidebarTab::Terminal]
            .into_iter()
            .find(|&tab| self.is_sidebar_tab_visible(tab))
            .unwrap_or(SidebarTab::Projects)
    }

    pub(crate) fn sidebar_tab(&self) -> SidebarTab {
        if self.is_sidebar_tab_visible(self.sidebar_tab) {
            self.sidebar_tab
        } else {
            self.fallback_sidebar_tab()
        }
    }

    pub(crate) fn set_sidebar_tab(&mut self, tab: SidebarTab, cx: &mut Context<Self>) {
        let tab = if self.is_sidebar_tab_visible(tab) {
            tab
        } else {
            self.fallback_sidebar_tab()
        };
        if self.sidebar_tab != tab {
            self.sidebar_tab = tab;
            self.project_filter_open = false;
            self.sm().store.tab = Some(tab.as_setting().into());
            self.s().store.save();
            cx.notify();
        }
    }

    pub(crate) fn set_sidebar_tab_enabled(
        &mut self,
        tab: SidebarTab,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.sidebar_tabs();
        match tab {
            SidebarTab::Projects => next.projects = enabled,
            SidebarTab::Bots => next.bots = enabled,
            SidebarTab::Terminal => next.terminal = enabled,
        }
        if next.enabled_count() == 0 {
            return;
        }
        self.sm().store.sidebar_tabs = next;
        let resolved = self.sidebar_tab();
        if self.sidebar_tab != resolved {
            self.sidebar_tab = resolved;
            self.project_filter_open = false;
            self.sm().store.tab = Some(resolved.as_setting().into());
        }
        self.s().store.save();
        cx.notify();
    }

    /// `(running, unread)` state for a sidebar tab in the active workspace.
    pub(crate) fn sidebar_tab_badge(&self, tab: SidebarTab) -> (bool, bool) {
        if self.device_reach().is_some_and(|(_, r)| r != crate::live::Reach::Connected) {
            return (false, false);
        }
        match tab {
            SidebarTab::Bots => self.bots_tab_badge(),
            SidebarTab::Terminal => (false, false),
            SidebarTab::Projects => {
                let s = self.s();
                let mut running = false;
                let mut unread = false;
                for t in s.store.threads.iter().filter(|t| {
                    !t.settled
                        && !t.is_bot_space()
                        && s.is_visible_thread(t)
                        && self.in_active_workspace(t)
                }) {
                    running |= s.running.contains(&t.id);
                    unread |= s.unread.contains(&t.id);
                }
                (running, unread)
            }
        }
    }

    pub fn render_sidebar(
        &mut self,
        terminal_workspace: Option<&Entity<crate::terminal_workspace::TerminalWorkspace>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.report();
        self.follow_workspace_device();
        self.ensure_tasks_tick(cx);
        self.clear_stale_project_drag(cx);
        if let Some(notice) = self.render_device_notice(true, cx) {
            return notice;
        }
        let theme = cx.theme().clone();
        let tab = self.sidebar_tab();
        let unified = self.sidebar_layout() == crate::threads::SidebarLayout::List;
        let show_projects = if unified {
            self.is_sidebar_tab_visible(SidebarTab::Projects)
        } else {
            tab == SidebarTab::Projects
        };
        let show_bots = if unified {
            self.is_sidebar_tab_visible(SidebarTab::Bots)
        } else {
            tab == SidebarTab::Bots
        };
        let show_terminal = unified && self.is_sidebar_tab_visible(SidebarTab::Terminal) && terminal_workspace.is_some();

        // Threads, as one list per project.
        enum Entry<'a> {
            Thread(&'a Thread),
        }
        impl Entry<'_> {
            fn created(&self) -> u64 {
                match self {
                    Entry::Thread(t) => t.effective_created_at(),
                }
            }

            fn id(&self) -> u64 {
                match self {
                    Entry::Thread(t) => t.id,
                }
            }
        }
        // One workspace at a time, picked at the top: its projects, chats, or bots.
        let shared = self.shared.clone();
        let shared = shared.borrow();
        let active_threads = || {
            shared
                .store
                .threads
                .iter()
                .filter(|t| !t.settled && !t.is_bot_space() && shared.is_visible_thread(t) && self.in_active_workspace(t))
        };
        let icon_button = |id: &'static str, icon: IconName| {
            crate::style::chrome_button(id)
                .child(Icon::new(icon).size(ICON))
                .text_color(theme.muted_foreground)
        };

        // One project picked in the filter menu: only it, opened.
        let selection = &self.shown_project;
        let is_local_workspace = self.machine.is_none();
        let mut list = div()
            .id(if unified {
                "unified-sidebar-list"
            } else {
                match tab {
                    SidebarTab::Projects => "project-list",
                    SidebarTab::Bots => "bot-list",
                    SidebarTab::Terminal => "terminal-list",
                }
            })
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(layout::SIDEBAR_INSET)
            .pt(layout::SPACE_2)
            .pb(layout::SPACE_2)
            .flex()
            .flex_col()
            .when(show_projects, |this| {
                this.on_drag_move(cx.listener(|this, event: &DragMoveEvent<DraggedProject>, _, cx| {
                    let drag = event.drag(cx).clone();
                    this.reorder_project_at(&drag.path, event.event.position, cx);
                }))
                .on_drop(cx.listener(|this, _: &DraggedProject, _, cx| {
                    this.finish_project_reorder(cx);
                }))
            })
            .when(show_projects && !unified, |this| {
                this.border_1()
                    .border_color(gpui_kit::transparent_black())
                    .can_drop(move |drag, _, _| {
                        drag.is::<DraggedProject>()
                            || (is_local_workspace && can_drop_project_folder(drag))
                    })
                    .drag_over::<ExternalPaths>(|style, _, _, cx| {
                        let theme = cx.theme();
                        style
                            .bg(theme.primary.opacity(0.08))
                            .border_color(theme.primary.opacity(0.65))
                    })
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                        this.add_dropped_projects(paths.paths(), window, cx);
                    }))
            });

        // The entries of one group, capped unless asked for all.
        let push_entries = |this: &Self,
                                list: Stateful<Div>,
                                key: Option<PathBuf>,
                                entries: &[Entry],
                                indent: bool,
                                flat: bool,
                                cx: &mut Context<Self>|
         -> Stateful<Div> {
            let all = if flat { this.all_flat_threads } else { this.long_projects.contains(&key) };
            let limit = if flat { 30 } else if indent { 3 } else { THREADS_PER_PROJECT };
            let shown = if all { entries.len() } else { entries.len().min(limit) };
            let mut list = list.child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(if flat { px(4.) } else { px(1.) })
                    .children(entries[..shown].iter().map(|entry| match entry {
                        Entry::Thread(t) => this.render_thread_row(t, indent, flat, cx),
                    })),
            );
            let more = entries.len() - shown;
            if more > 0 {
                list = list.child(
                    div()
                        .id(SharedString::from(if flat { "more-flat-threads".into() } else { format!("more-{key:?}") }))
                        .h(layout::CONTROL)
                        .pl(layout::SIDEBAR_ROW_INSET + avatar_size(cx) + layout::SPACE_2)
                        .flex()
                        .items_center()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .cursor_pointer()
                        .hover(|this| this.text_color(theme.foreground))
                        .child(tf("More ({n})", &[("n", more.to_string())]))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if flat {
                                this.all_flat_threads = true;
                            } else {
                                this.long_projects.insert(key.clone());
                            }
                            cx.notify();
                        })),
                );
            }
            list
        };

        let section_header = |this: &Self,
                              id: &'static str,
                              label: &'static str,
                              section_tab: SidebarTab,
                              collapsible: bool,
                              top_gap: bool,
                              cx: &mut Context<Self>| {
            let collapsed = collapsible && this.collapsed_sections.contains(&section_tab);
            div()
                .flex_none()
                .when(top_gap, |d| d.mt(layout::SPACE_3))
                .h(layout::SIDEBAR_NAV_ROW)
                .flex()
                .items_center()
                .px(layout::SIDEBAR_ROW_INSET)
                .child(
                    div()
                        .id(id)
                        .flex_1()
                        .h_full()
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_1)
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(t(label))
                        .when(collapsible, |d| {
                            d.cursor_pointer()
                                .hover(|d| d.text_color(theme.foreground))
                                .child(
                                    Icon::new(if collapsed {
                                        IconName::ChevronRight
                                    } else {
                                        IconName::ChevronDown
                                    })
                                    .size(px(12.)),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.collapsed_sections.insert(section_tab) {
                                        this.collapsed_sections.remove(&section_tab);
                                    }
                                    cx.notify();
                                }))
                        }),
                )
        };

        let mut section_count = 0usize;

        if show_projects {
        let projects_collapsed = self.collapsed_sections.contains(&SidebarTab::Projects);
        let mut projects_section = div()
            .id("projects-drop-zone")
            .flex_none()
            .flex()
            .flex_col()
            .when(unified, |this| {
                this.mx(px(-1.))
                    .rounded(layout::RADIUS)
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .can_drop(move |drag, _, _| is_local_workspace && can_drop_project_folder(drag))
                    .drag_over::<ExternalPaths>(|style, _, _, cx| {
                        let theme = cx.theme();
                        style
                            .bg(theme.primary.opacity(0.08))
                            .border_color(theme.primary.opacity(0.65))
                    })
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                        this.add_dropped_projects(paths.paths(), window, cx);
                    }))
            })
            .child(
                section_header(self, "projects-section", "Projects", SidebarTab::Projects, true, section_count > 0, cx)
                    .child(self.render_project_filter(cx))
                    .child(
                        icon_button("add-project", IconName::FolderPlus)
                            .on_click(cx.listener(|this, _, window, cx| this.open_project_dialog(None, window, cx)))
                            .app_tooltip(t("Open Folder (⌘O)")),
                    ),
            );
        section_count += 1;

        if !projects_collapsed {
        if shared.store.flat_project_threads {
            let workspace = shared.store.workspaces.iter().find(|w| Some(&w.id) == self.workspace.as_ref());
            let mut entries: Vec<_> = active_threads()
                .filter(|thread| {
                    selection.includes(thread.project.as_deref())
                        && thread.project.as_ref().is_none_or(|path| {
                            workspace.is_none_or(|workspace| !workspace.removed(path))
                        })
                })
                .collect();
            entries.sort_by_key(|thread| (std::cmp::Reverse(thread.effective_created_at()), thread.id));
            let entries: Vec<_> = entries.into_iter().map(Entry::Thread).collect();
            if entries.is_empty() {
                projects_section = projects_section.child(div().px(layout::SIDEBAR_ROW_INSET).py_1().text_size(TEXT)
                    .text_color(theme.muted_foreground).child(t("No threads yet")));
            }
            projects_section = push_entries(self, projects_section, None, &entries, false, true, cx);
        } else {
            // Ordered, so equal timestamps never reshuffle from one frame to the next.
            let mut groups: std::collections::BTreeMap<Option<PathBuf>, Vec<Entry>> = Default::default();
            for thread in active_threads() {
                groups.entry(thread.project.clone()).or_default().push(Entry::Thread(thread));
            }
            for entries in groups.values_mut() {
                entries.sort_by(|a, b| {
                    b.created().cmp(&a.created()).then_with(|| a.id().cmp(&b.id()))
                });
            }

            let (mut projects, _) = self.ordered_sidebar_projects_with(&shared);
            match selection {
                ProjectSelection::All => {}
                ProjectSelection::NoProject => projects.clear(),
                ProjectSelection::Project(shown) => {
                    projects.retain(|p| p == shown);
                    if projects.is_empty() {
                        projects.push(shown.clone());
                    }
                }
            }
            let hidden_projects = if self.all_projects || *selection != ProjectSelection::All {
                0
            } else {
                projects.len().saturating_sub(SIDEBAR_PROJECT_LIMIT)
            };
            projects.truncate(projects.len() - hidden_projects);
            self.project_bounds.borrow_mut().clear();
            let can_reorder = *selection == ProjectSelection::All && projects.len() > 1;

            for project in &projects {
                let key = Some(project.clone());
                let entries: &[Entry] = groups.get(&key).map(Vec::as_slice).unwrap_or(&[]);
                let name: SharedString = project_label(project).into();
                let icon = self.project_icon(project);
                let expanded = *selection != ProjectSelection::All || self.expanded_projects.contains(project);
                let current = self.project.as_ref() == Some(project) && !self.is_terminal_tab_active();
                let live = entries.iter().any(|e| match e {
                    Entry::Thread(t) => self.s().running.contains(&t.id),
                });
                let count = entries.len();
                let path = project.clone();
                let is_being_dragged = self.dragging_project.as_ref() == Some(project);
                let project_bounds = self.project_bounds.clone();
                let measure_path = project.clone();
                let measure = canvas(
                    move |bounds, _, _| {
                        project_bounds.borrow_mut().insert(measure_path.clone(), bounds);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0();
                let drag_payload = DraggedProject {
                    path: project.clone(),
                    name: name.clone(),
                    icon: icon.clone(),
                };
                let drag_path = project.clone();
                let panel_drag = cx.entity().downgrade();
                projects_section = projects_section.child(
                    div()
                        .id(SharedString::from(format!("project-{}", project.display())))
                        .group("project")
                        .relative()
                        .mt(layout::SPACE_1)
                        .h(layout::SIDEBAR_NAV_ROW)
                        .flex_none()
                        .pl(layout::SIDEBAR_ROW_INSET)
                        .pr(layout::SPACE_2)
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_2)
                        .rounded(layout::RADIUS)
                        .border_1()
                        .border_color(gpui_kit::transparent_black())
                        .cursor_pointer()
                        .text_size(TEXT)
                        .when(is_being_dragged, |this| {
                            this.opacity(0.38)
                                .bg(theme.primary.opacity(0.08))
                                .border_color(theme.primary.opacity(0.35))
                        })
                        .when(!is_being_dragged && current && self.active.is_none(), |this| {
                            this.bg(theme.list_active)
                        })
                        .when(!is_being_dragged, |this| this.hover(|this| this.bg(theme.list_hover)))
                        .when(can_reorder, |this| {
                            this.on_drag(drag_payload, move |drag, _, _, cx| {
                                let _ = panel_drag.update(cx, |this, cx| {
                                    this.dragging_project = Some(drag_path.clone());
                                    cx.notify();
                                });
                                let drag_view = cx.new(|_| drag.clone());
                                let panel_release = panel_drag.clone();
                                cx.observe_release(&drag_view, move |_, cx| {
                                    let _ = panel_release.update(cx, |this, cx| {
                                        this.finish_project_reorder(cx);
                                    });
                                })
                                .detach();
                                drag_view
                            })
                        })
                        .child(measure)
                        .child(ProjectAvatar {
                            project: project.clone(),
                            name: name.clone(),
                            icon,
                            size: None,
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_color(theme.foreground)
                                .font_weight(FontWeight::MEDIUM)
                                .child(name),
                        )
                        .child(
                            // The live dot and count, and over them on hover:
                            // the project's menu and a new thread in it.
                            div()
                                .relative()
                                .w(layout::CONTROL * 2.)
                                .h(layout::CONTROL)
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_end()
                                .when(live || (count > 0 && !expanded), |this| {
                                    let show_count = count > 0 && !expanded;
                                    this.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_end()
                                            .group_hover("project", |this| this.invisible())
                                            .when(live, |this| {
                                                let dot = div().flex_none().size(px(6.)).rounded_full().bg(theme.success);
                                                if show_count {
                                                    this.child(dot)
                                                } else {
                                                    this.child(
                                                        div()
                                                            .w(layout::CONTROL)
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .child(dot),
                                                    )
                                                }
                                            })
                                            .when(show_count, |this| {
                                                this.child(
                                                    div().id("project-thread-count")
                                                        .w(layout::CONTROL)
                                                        .text_center()
                                                        .text_color(theme.muted_foreground)
                                                        .child(count.to_string()),
                                                )
                                            }),
                                    )
                                })
                                .child(
                                    div().id("project-actions")
                                        .absolute().inset_0()
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .invisible()
                                        .group_hover("project", |this| this.visible())
                                        .child(Self::project_actions(project, layout::CONTROL, true, cx)),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.expanded_projects.insert(path.clone()) {
                                this.expanded_projects.remove(&path);
                            }
                            cx.notify();
                        }))
                        .context_menu(project_menu(cx.entity().downgrade(), project.clone())),
                );
                if expanded {
                    projects_section = push_entries(self, projects_section, key, entries, true, false, cx);
                }
            }
            if hidden_projects > 0 {
                projects_section = projects_section.child(
                    div()
                        .id("show-more-projects")
                        .h(layout::SIDEBAR_ROW)
                        .flex_none()
                        .px(layout::SIDEBAR_ROW_INSET)
                        .flex()
                        .items_center()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .cursor_pointer()
                        .hover(|this| this.text_color(theme.foreground))
                        .child(tf("More projects ({n})", &[("n", hidden_projects.to_string())]))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.all_projects = true;
                            cx.notify();
                        })),
                );
            }
            if selection.includes(None) {
                let entries: &[Entry] = groups.get(&None).map(Vec::as_slice).unwrap_or(&[]);
                let expanded = *selection != ProjectSelection::All || self.no_project_expanded;
                let current = self.project.is_none() && !self.is_terminal_tab_active();
                let live = entries.iter().any(|e| match e {
                    Entry::Thread(t) => self.s().running.contains(&t.id),
                });
                let count = entries.len();
                let size = avatar_size(cx);
                let avatar = div()
                    .flex_none()
                    .size(size)
                    .rounded((size * 0.23).min(px(5.)))
                    .bg(theme.foreground.opacity(0.08))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(crate::icons::chat().size(size * 0.6).text_color(theme.muted_foreground));
                projects_section = projects_section.child(
                    div()
                        .id("project-none")
                        .group("project")
                        .mt(layout::SPACE_1)
                        .h(layout::SIDEBAR_NAV_ROW)
                        .flex_none()
                        .pl(layout::SIDEBAR_ROW_INSET)
                        .pr(layout::SPACE_2)
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_2)
                        .rounded(layout::RADIUS)
                        .cursor_pointer()
                        .text_size(TEXT)
                        .when(current && self.active.is_none(), |this| this.bg(theme.list_active))
                        .hover(|this| this.bg(theme.list_hover))
                        .child(avatar)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .text_color(theme.foreground)
                                .font_weight(FontWeight::MEDIUM)
                                .child(t("No project")),
                        )
                        .child(
                            div()
                                .relative()
                                .w(layout::CONTROL * 2.)
                                .h(layout::CONTROL)
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_end()
                                .when(live || (count > 0 && !expanded), |this| {
                                    let show_count = count > 0 && !expanded;
                                    this.child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_end()
                                            .group_hover("project", |this| this.invisible())
                                            .when(live, |this| {
                                                let dot = div().flex_none().size(px(6.)).rounded_full().bg(theme.success);
                                                if show_count {
                                                    this.child(dot)
                                                } else {
                                                    this.child(
                                                        div()
                                                            .w(layout::CONTROL)
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .child(dot),
                                                    )
                                                }
                                            })
                                            .when(show_count, |this| {
                                                this.child(
                                                    div().id("no-project-thread-count")
                                                        .w(layout::CONTROL)
                                                        .text_center()
                                                        .text_color(theme.muted_foreground)
                                                        .child(count.to_string()),
                                                )
                                            }),
                                    )
                                })
                                .child(
                                    div().id("no-project-actions")
                                        .absolute().inset_0()
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .invisible()
                                        .group_hover("project", |this| this.visible())
                                        .child(Self::no_project_actions(layout::CONTROL, cx)),
                                ),
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.no_project_expanded = !this.no_project_expanded;
                            cx.notify();
                        }))
                        .context_menu(no_project_menu(cx.entity().downgrade())),
                );
                if expanded {
                    if entries.is_empty() {
                        projects_section = projects_section.child(
                            div()
                                .pl(layout::SIDEBAR_ROW_INSET + size + layout::SPACE_2)
                                .py_1()
                                .text_size(TEXT)
                                .text_color(theme.muted_foreground)
                                .child(t("No threads yet")),
                        );
                    } else {
                        projects_section = push_entries(self, projects_section, None, entries, true, false, cx);
                    }
                }
            }
        }
        }
        list = list.child(projects_section);
        }

        if show_bots {
            // ---- Bots: their private chats and group chats.
            let bots_collapsed = unified && self.collapsed_sections.contains(&SidebarTab::Bots);
            list = self.render_bots_section(list, unified, bots_collapsed, section_count > 0, cx);
            section_count += 1;
        }

        if show_terminal {
            if let Some(tw) = terminal_workspace {
                let terminal_collapsed = self.collapsed_sections.contains(&SidebarTab::Terminal);
                let tw_add_group = tw.clone();
                let active_term = self.active_terminal_tab();
                list = list.child(
                    section_header(self, "terminal-section", "Terminal", SidebarTab::Terminal, unified, section_count > 0, cx)
                        .id("terminal-section-row")
                        .child(
                            icon_button("new-terminal-group", IconName::FolderPlus)
                                .accessibility_label(t("New Group"))
                                .on_click(move |_, window, cx| {
                                    tw_add_group.update(cx, |tw, cx| tw.create_page(None, None, window, cx));
                                })
                                .app_tooltip(t("New Group")),
                        ),
                );
                if !terminal_collapsed {
                    let pages_el = tw.update(cx, |tw, cx| {
                        tw.render_embedded_pages(active_term.as_deref(), cx)
                    });
                    list = list.child(pages_el);
                }
            }
        }

        // ---- Archived threads: out of the lists above, kept until deleted.
        let mut archived: Vec<Entry> = shared
            .store
            .threads
            .iter()
            .filter(|t| {
                if !t.settled
                    || t.member_of.is_some()
                    || t.group.is_some()
                    || t.is_bot_space()
                    || !shared.is_visible_thread(t)
                    || !self.in_active_workspace(t)
                {
                    return false;
                }
                show_projects && selection.includes(t.project.as_deref())
            })
            .map(Entry::Thread)
            .collect();
        if !archived.is_empty() {
            archived.sort_by(|a, b| b.created().cmp(&a.created()).then_with(|| a.id().cmp(&b.id())));
            list = list.child(
                div()
                    .id("archived")
                    .mt(layout::SPACE_3)
                    .mb(layout::SPACE_2)
                    .h(layout::SIDEBAR_NAV_ROW)
                    .flex_none()
                    .px(layout::SIDEBAR_ROW_INSET)
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_1)
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .hover(|this| this.text_color(theme.foreground))
                    .cursor_pointer()
                    .child(t("Archived"))
                    .child(
                        Icon::new(if self.archived_expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(px(12.)),
                    )
                    .child(div().flex_1())
                    .child(archived.len().to_string())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.archived_expanded = !this.archived_expanded;
                        cx.notify();
                    })),
            );
            if self.archived_expanded {
                list = push_entries(self, list, Some(PathBuf::from("archived:")), &archived, false, false, cx);
            }
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(list)
            .into_any_element()
    }

    // ---- Conversation -------------------------------------------------------

    pub fn render_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.report();
        // A bot's private chat and a group chat share the conversation view.
        if let Some(id) = self.active_thread().filter(|t| t.group.is_some()).map(|t| t.id) {
            return self.render_group_chat(id, window, cx);
        }
        let (id, target) = {
            let thread = self.active_thread()
                .filter(|t| !t.items.is_empty() || self.s().pending_prompts.contains_key(&t.id));
            (thread.as_ref().map(|t| t.id), self.project_target(thread.as_deref()))
        };
        if let Some(active_id) = self.active {
            let (unloaded, loading, error) = {
                let s = self.s();
                (
                    s.is_remote_unloaded(active_id),
                    s.loading_remote.contains(&active_id),
                    s.load_errors.get(&active_id).cloned(),
                )
            };
            if unloaded {
                self.poll_project_git(target, cx);
                if !loading && error.is_none() {
                    self.request_remote_thread(active_id, false);
                }
                return self.render_remote_loading(active_id, error, cx);
            }
        }
        self.poll_project_git(target, cx);
        let theme = cx.theme().clone();
        let Some(id) = id else {
            return self.render_empty(window, cx);
        };
        self.sync_chat_rows(id, cx);

        // Only the rows in view (and a margin) are laid out; the rest keep
        // the height they were last measured at.
        let rows = list(
            self.chat_list.clone(),
            // Each row is laid out on its own, so `mx_auto` inside has no
            // parent to center against: a full-width row centers it.
            cx.processor(|this: &mut Self, ix: usize, window, cx| {
                div().w_full().flex().justify_center().child(this.render_chat_row(ix, window, cx)).into_any_element()
            }),
        )
        .size_full();

        let composer = self.composer_view.clone();

        div()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(theme.background)
            .child(
                div()
                    .id("messages")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(rows)
                    .child(self.measure_rail_room(cx))
                    .children(self.render_question_rail(cx)),
            )
            .when(!self.follow, |this| {
                // Back to the newest message, and following it again.
                this.child(
                    div().w_full().flex_none().flex().justify_center().h(px(0.)).child(
                        div()
                            .id("jump-to-latest")
                            .mt(px(-44.))
                            .h(px(30.))
                            .px_3()
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_1)
                            .rounded_full()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.popover)
                            .shadow_sm()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .cursor_pointer()
                            .hover(|this| this.text_color(theme.foreground))
                            .child(Icon::new(IconName::ArrowDown).size(ICON))
                            .child(t("Latest"))
                            .on_click(cx.listener(|this, _, _, cx| this.pin_to_bottom(cx))),
                    ),
                )
            })
            .child(
                div()
                    .w_full()
                    .when_some(crate::style::composer_max(cx), |d, w| d.max_w(w))
                    .mx_auto()
                    .px(layout::SPACE_6)
                    .pb(layout::SPACE_4)
                    .flex_none()
                    .child(composer),
            )
            .into_any_element()
    }

    /// The questions asked in the conversation shown, as (row, question on
    /// one line, the first paragraph of its answer as Markdown).
    fn rail_questions(&self) -> Vec<(usize, String, String)> {
        let Some(thread) = self.active_thread() else { return Vec::new() };
        let one_line = |text: &str, max: usize| {
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            match flat.char_indices().nth(max) {
                Some((cut, _)) => format!("{}…", &flat[..cut]),
                None => flat,
            }
        };
        self.chat_turns
            .iter()
            .enumerate()
            .filter_map(|(row, turn)| {
                let ChatItem::User(message) = thread.items.get(turn.user?)? else { return None };
                let question = if message.text.trim().is_empty() && !message.images.is_empty() {
                    "🖼".to_string()
                } else {
                    one_line(&message.text, 80)
                };
                let answer = turn
                    .visible
                    .iter()
                    .chain(turn.work.iter().rev())
                    .find_map(|&ix| match thread.items.get(ix) {
                        Some(ChatItem::Assistant(text)) => first_paragraph(&without_control_lines(text)),
                        _ => None,
                    })
                    .unwrap_or_default();
                Some((row, question, answer))
            })
            .collect()
    }

    /// A mark per question down the transcript's left edge, the one in view
    /// drawn longer: pointing at one shows the question and the start of its
    /// answer, clicking one scrolls to it.
    fn render_question_rail(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // A narrow transcript has no margin beside its text: the marks would
        // sit on it.
        if !self.rail_fits {
            return None;
        }
        let questions = &self.chat_rail_questions;
        if questions.len() < 2 {
            return None;
        }
        let theme = cx.theme().clone();
        // The question whose turn the view's top is in.
        let current = questions.iter().rposition(|(row, _, _)| *row <= self.chat_top).unwrap_or(0);
        // Many questions pack closer, so the rail stays short.
        let slot = px((360. / questions.len() as f32).clamp(4., 12.));
        let marks = questions.iter().enumerate().map(|(n, (row, question, answer))| {
            let row = *row;
            let question = question.clone();
            let answer = answer.clone();
            let here = n == current;
            let hovered = self.rail_hover == Some(row);
            div()
                .id(("question-mark", row))
                .relative()
                .w(px(24.))
                .h(slot)
                .flex()
                .items_center()
                .cursor_pointer()
                .child(
                    div()
                        .h(px(2.))
                        .w(px(if here || hovered { 16. } else { 8. }))
                        .rounded_full()
                        .bg(if here || hovered { theme.foreground } else { theme.muted_foreground.opacity(0.4) }),
                )
                .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                    if *hovering {
                        this.rail_hover = Some(row);
                    } else if this.rail_hover == Some(row) {
                        this.rail_hover = None;
                    }
                    cx.notify();
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.follow = false;
                    this.chat_list.scroll_to(ListOffset { item_ix: row, offset_in_item: px(0.) });
                    cx.notify();
                }))
                .when(hovered, |this| {
                    this.child(
                        div()
                            .absolute()
                            .left(px(28.))
                            .top(px(-12.))
                            .w(px(320.))
                            .p(layout::SPACE_3)
                            .flex()
                            .flex_col()
                            .gap(layout::SPACE_1)
                            .rounded(layout::RADIUS)
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.popover)
                            .shadow_md()
                            .text_size(TEXT)
                            .child(
                                div()
                                    .text_color(theme.foreground)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(question),
                            )
                            .when(!answer.is_empty(), |this| {
                                // At most three lines: clamped with an ellipsis,
                                // and cut at that height whatever block it is.
                                this.child(
                                    div()
                                        .text_color(theme.muted_foreground)
                                        .line_height(relative(1.6))
                                        .line_clamp(3)
                                        .max_h(rems(1.6 * 3.))
                                        .overflow_hidden()
                                        .child(crate::style::markdown(
                                            ("rail-answer", row),
                                            answer.clone(),
                                            cx,
                                        )),
                                )
                            }),
                    )
                })
        });
        Some(
            div()
                .absolute()
                .left(layout::SPACE_3)
                .top_0()
                .bottom_0()
                .flex()
                .flex_col()
                .justify_center()
                .child(div().flex().flex_col().children(marks))
                .into_any_element(),
        )
    }

    /// Notes, as the transcript is laid out, whether the question rail fits
    /// beside its text column; drawing nothing.
    fn measure_rail_room(&self, cx: &mut Context<Self>) -> AnyElement {
        // The rail and a gap, on each side of the centered column.
        let needed = crate::style::content_max(cx)
            .map(|w| w + layout::SPACE_6 * 2.)
            .unwrap_or(px(f32::INFINITY));
        let panel = cx.entity().downgrade();
        let fits = self.rail_fits;
        div()
            .absolute()
            .inset_0()
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let now = bounds.size.width >= needed;
                        if now != fits {
                            panel
                                .update(cx, |this, cx| {
                                    this.rail_fits = now;
                                    if !now {
                                        this.rail_hover = None;
                                    }
                                    cx.notify();
                                })
                                .ok();
                        }
                    },
                    |_, _, _, _| {},
                )
                .size_full(),
            )
            .into_any_element()
    }

    /// Bring the transcript's rows up to date with thread `id`: one per
    /// turn, then the "Working…" line while it runs, then a bottom margin.
    /// Rows whose signature changed are measured again; the others keep
    /// their height, so a growing reply touches one row.
    fn sync_chat_rows(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some((turns, pending, sigs)) = self.chat_rows(id) else { return };
        let switched = self.chat_thread != Some(id);
        let mut changed = switched;
        if switched {
            self.chat_thread = Some(id);
            self.chat_top = 0;
            self.rail_hover = None;
            self.chat_markdown.borrow_mut().reset(id);
            self.chat_list.reset(sigs.len());
            if self.follow {
                self.chat_list.set_follow_mode(FollowMode::Tail);
            }
        } else {
            let old = self.chat_sigs.len();
            let shared = old.min(sigs.len());
            for ix in (0..shared).filter(|&ix| self.chat_sigs[ix] != sigs[ix]) {
                self.chat_list.remeasure_items(ix..ix + 1);
                changed = true;
            }
            if old != sigs.len() {
                self.chat_list.splice(shared..old, sigs.len() - shared);
                changed = true;
            }
        }
        self.chat_turns = turns;
        self.chat_pending = pending;
        self.chat_sigs = sigs;
        if changed {
            self.chat_rail_questions = self.rail_questions();
        }
        if switched {
            // Pre-parse the turns just above the latest turn in the background
            // so scrolling upward does not hit unparsed >4 KB markdown rows.
            let end = self.chat_turns.len().saturating_sub(1);
            let start = end.saturating_sub(3);
            self.prewarm_chat_markdown(id, start..end, cx);
        }
    }

    fn ensure_chat_markdown(
        &self,
        thread_id: u64,
        row: usize,
        item_ix: usize,
        part: u16,
        raw_text: &str,
        live: bool,
        cx: &mut Context<Self>,
    ) -> Entity<TextViewState> {
        let normalized = crate::style::normalize_markdown_bold_cached(SharedString::from(raw_text.to_string()));
        let key = MarkdownCacheKey { thread_id, item_ix, part };
        let existing = {
            let mut cache = self.chat_markdown.borrow_mut();
            cache.register_row_key(row, key);
            cache.entries.get_mut(&key).map(|entry| {
                entry.row = row;
                entry.live = live;
                let changed = entry.source != normalized;
                if changed {
                    entry.source = normalized.clone();
                }
                (entry.state.clone(), changed)
            })
        };
        if let Some((state, changed)) = existing {
            if changed {
                state.update(cx, |s, cx| s.set_text(normalized.as_ref(), cx));
                let rendered = state.read(cx).rendered_text();
                if let Some(entry) = self.chat_markdown.borrow_mut().entries.get_mut(&key) {
                    entry.last_rendered = rendered;
                }
            }
            return state;
        }

        let state = cx.new(|cx| TextViewState::markdown(normalized.as_ref(), cx));
        let last_rendered = state.read(cx).rendered_text();
        let observe = cx.observe(&state, move |this, state, cx| {
            let rendered = state.read(cx).rendered_text();
            let row_to_remeasure = {
                let mut cache = this.chat_markdown.borrow_mut();
                cache.entries.get_mut(&key).and_then(|entry| {
                    if rendered == entry.last_rendered {
                        None
                    } else {
                        entry.last_rendered = rendered;
                        Some(entry.row)
                    }
                })
            };
            if let Some(row) = row_to_remeasure {
                this.chat_list.remeasure_items(row..row + 1);
                cx.notify();
            }
        });
        let mut cache = self.chat_markdown.borrow_mut();
        cache.register_row_key(row, key);
        cache.entries.insert(
            key,
            CachedMarkdownEntry {
                row,
                live,
                source: normalized,
                state: state.clone(),
                last_rendered,
                _observe: observe,
            },
        );
        state
    }

    fn chat_markdown_view(
        &self,
        thread_id: u64,
        row: Option<usize>,
        item_ix: usize,
        part: u16,
        text: &str,
        live: bool,
        cx: &mut Context<Self>,
    ) -> TextView {
        let Some(row) = row.filter(|_| self.chat_thread == Some(thread_id)) else {
            let fallback_key = thread_id
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ ((item_ix as u64).wrapping_mul(64) + part as u64);
            return crate::style::markdown(
                ("msg", fallback_key),
                text.to_string(),
                cx,
            )
            .selectable(true);
        };
        let state = self.ensure_chat_markdown(thread_id, row, item_ix, part, text, live, cx);
        crate::style::markdown_with_state(&state, cx).selectable(true)
    }

    fn prewarm_chat_markdown(&self, id: u64, rows: std::ops::Range<usize>, cx: &mut Context<Self>) {
        if self.chat_thread != Some(id) || rows.is_empty() {
            return;
        }
        let to_warm: Vec<(usize, usize, String)> = {
            let s = self.s();
            let Some(thread) = s.thread(id) else { return };
            let running = s.running.contains(&id);
            let last = self.chat_turns.len().saturating_sub(1);
            let mut out = Vec::new();
            for row in rows {
                let Some(turn) = self.chat_turns.get(row) else { continue };
                if running && row == last && turn.end.is_none() {
                    continue;
                }
                for &ix in &turn.visible {
                    if let Some(ChatItem::Assistant(text)) = thread.items.get(ix)
                        && crate::threads::provider_error(text).is_none()
                        && !self.chat_markdown.borrow().contains(id, ix, 0)
                    {
                        let clean = without_control_lines(text);
                        if !clean.trim().is_empty()
                            && !has_ui_cards(&clean)
                            && extract_choice_card_from_text(&clean).is_none()
                        {
                            out.push((row, ix, clean.into_owned()));
                        }
                    }
                }
            }
            out
        };
        for (row, ix, text) in to_warm {
            let _ = self.ensure_chat_markdown(id, row, ix, 0, &text, false, cx);
        }
    }

    fn chat_rows(&self, id: u64) -> Option<(Vec<Turn>, Vec<PendingPrompt>, Vec<u64>)> {
        use std::hash::{Hash as _, Hasher as _};
        let s = self.s();
        let thread = s.thread(id)?;
        let running = s.running.contains(&id);
        let paused = s.paused_for_card.contains(&id);
        let show_live_status = running && !paused;
        let turns = split_turns(&thread.items);
        let pending: Vec<PendingPrompt> = s
            .pending_prompts
            .get(&id)
            .into_iter()
            .flatten()
            .filter(|prompt| show_pending_in_transcript(&prompt.state))
            .cloned()
            .collect();
        let last = turns.len().saturating_sub(1);
        let mut sigs: Vec<u64> = turns
            .iter()
            .enumerate()
            .map(|(n, turn)| {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                let is_latest = n == last;
                let live = is_latest && show_live_status && turn.end.is_none();
                let probe_rev = if thread.machine.is_some() { self.remote_probe_rev } else { 0 };
                let highlighted = self.highlighted_turn == Some((id, n));
                (n, turn.user, live, is_latest, running, paused, turn.end, turn.ms, probe_rev, self.connector_card_rev, self.choice_card_rev, self.ui_card_rev)
                    .hash(&mut h);
                highlighted.hash(&mut h);
                for &ix in turn.user.iter().chain(&turn.work).chain(&turn.visible) {
                    let item = &thread.items[ix];
                    (ix, std::mem::discriminant(item), crate::threads::item_weight(item)).hash(&mut h);
                    let key = (id, ix);
                    (
                        self.expanded.contains(&key),
                        self.groups.get(&key),
                        self.worked.contains(&key),
                        self.copied == Some(key),
                    )
                        .hash(&mut h);
                }
                h.finish()
            })
            .collect();
        for (p_ix, prompt) in pending.iter().enumerate() {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            let row_ix = turns.len() + p_ix;
            (
                u64::MAX - 2,
                row_ix,
                &prompt.turn_id,
                &prompt.message.text,
                &prompt.message.images,
                prompt.message.fresh,
                &prompt.message.task,
                prompt.message.at,
            )
                .hash(&mut h);
            match &prompt.state {
                PromptState::Waiting => 0u8.hash(&mut h),
                PromptState::Sending => 1u8.hash(&mut h),
                PromptState::Accepted { queued } => (2u8, queued).hash(&mut h),
                PromptState::Failed(err) => (3u8, err).hash(&mut h),
            }
            if thread.machine.is_some() {
                self.remote_probe_rev.hash(&mut h);
            }
            (self.copied == Some((id, usize::MAX - p_ix))).hash(&mut h);
            sigs.push(h.finish());
        }
        if show_live_status {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            let status = s
                .notes
                .get(&id)
                .cloned()
                .unwrap_or_else(|| live_turn_status(&thread.items, turns.last(), self.project.as_deref()));
            (u64::MAX - 1, status).hash(&mut h);
            sigs.push(h.finish());
        }
        sigs.push(u64::MAX);
        Some((turns, pending, sigs))
    }

    /// One row of the transcript: a turn, an in-flight/failed user prompt,
    /// the "Working…" line, or the bottom margin.
    fn render_chat_row(&self, n: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let mut row = div()
            .w_full()
            .min_w_0()
            .when_some(crate::style::content_max(cx), |d, w| d.max_w(w))
            .mx_auto()
            .px(layout::SPACE_6)
            .flex()
            .flex_col();
        let Some(thread) = self.active_thread() else { return row.into_any_element() };
        let running = self.s().running.contains(&thread.id);
        let show_live_status = running && !self.s().paused_for_card.contains(&thread.id);
        let Some(turn) = self.chat_turns.get(n) else {
            let pending_start = self.chat_turns.len();
            if let Some(prompt) = self.chat_pending.get(n.saturating_sub(pending_start)) {
                let pending_ix = n - pending_start;
                if n == 0 {
                    row = row.pt(layout::SPACE_6);
                }
                return row
                    .child(
                        div()
                            .when(n > 0, |this| this.mt(px(40.)))
                            .child(self.render_pending_user_message(thread.id, pending_ix, prompt, cx)),
                    )
                    .into_any_element();
            }
            if show_live_status && n == pending_start + self.chat_pending.len() {
                let status = self
                    .s()
                    .notes
                    .get(&thread.id)
                    .cloned()
                    .unwrap_or_else(|| live_turn_status(&thread.items, self.chat_turns.last(), self.project.as_deref()));
                return row
                    .child(
                        div()
                            .mt(px(16.))
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(TEXT)
                            .text_color(cx.theme().muted_foreground)
                            .child(ShimmerText::new(status).id("working")),
                    )
                    .into_any_element();
            }
            return row.h(layout::SPACE_6).into_any_element();
        };
        if n == 0 {
            row = row.pt(layout::SPACE_6);
        }
        if self.highlighted_turn == Some((thread.id, n)) {
            let accent = cx.theme().primary;
            row = row
                .rounded(layout::RADIUS)
                .bg(accent.opacity(0.07))
                .border_l_2()
                .border_color(accent);
        }
        let mut first = n == 0;
        if let Some(user) = turn.user {
            row = row.child(
                div()
                    .when(!first, |this| this.mt(px(40.)))
                    .child(self.render_item(thread.id, user, &thread.items[user], false, cx)),
            );
            first = false;
        }
        let is_latest = n + 1 == self.chat_turns.len();
        let live = is_latest && show_live_status && turn.end.is_none();
        let next_user_text = self.chat_turns.get(n + 1).and_then(|next| {
            next.user.and_then(|ix| match thread.items.get(ix) {
                Some(ChatItem::User(msg)) => Some(msg.text.as_str()),
                _ => None,
            })
        });
        row = self.render_turn_body(
            row,
            &thread,
            Some(n),
            turn,
            live,
            is_latest,
            first,
            next_user_text,
            Some(window),
            cx,
        );
        if let Some(end) = turn.end {
            row = row.child(self.render_turn_actions(thread.id, &thread.items, turn, end, cx));
        }
        row.into_any_element()
    }

    /// A chat owns the published reply; its member owns the tools, images
    /// and approvals. Render those against the member's real item indices.
    fn render_member_work(
        &self,
        member: &Thread,
        range: std::ops::Range<usize>,
        live: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let start = range.start;
        let is_latest = range.end >= member.items.len();
        let work = Turn::member_work(&member.items, range)?;
        let key = SharedString::from(format!("member-work-{}-{start}", member.id));
        let body = self.render_turn_body(
            div().w_full().min_w_0().flex().flex_col(),
            member,
            None,
            &work,
            live,
            is_latest,
            true,
            None,
            None,
            cx,
        );
        Some(div().id(key).min_w_0().child(body).into_any_element())
    }

    #[allow(clippy::too_many_arguments)]
    fn render_turn_body(
        &self,
        mut row: Div,
        thread: &Thread,
        chat_row: Option<usize>,
        turn: &Turn,
        live: bool,
        is_latest: bool,
        first: bool,
        next_user_text: Option<&str>,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = cx.theme().clone();
        let (machine, workspace) = self.thread_location(thread.id);
        let ui_card_items: Vec<(usize, Vec<MessageSegment>)> = if !live {
            turn.visible
                .iter()
                .copied()
                .filter_map(|ix| {
                    let ChatItem::Assistant(text) = thread.items.get(ix)? else {
                        return None;
                    };
                    if crate::threads::provider_error(text).is_some() {
                        return None;
                    }
                    let clean = without_control_lines(text);
                    has_ui_cards(&clean).then(|| (ix, split_message_ui_segments(&clean)))
                })
                .collect()
        } else {
            Vec::new()
        };
        let choice_card = (!live)
            .then(|| {
                turn.visible.iter().rev().copied().find_map(|ix| {
                    if ui_card_items.iter().any(|(ui_ix, _)| *ui_ix == ix) {
                        return None;
                    }
                    let ChatItem::Assistant(text) = thread.items.get(ix)? else {
                        return None;
                    };
                    if crate::threads::provider_error(text).is_some() {
                        return None;
                    }
                    let clean = without_control_lines(text);
                    extract_choice_card_from_text(&clean).map(|card| (ix, card))
                })
            })
            .flatten();
        let choice_item_ix = choice_card.as_ref().map(|(ix, _)| *ix);
        let visible_without_choice: Vec<usize> = turn
            .visible
            .iter()
            .copied()
            .filter(|&ix| {
                Some(ix) != choice_item_ix && !ui_card_items.iter().any(|(ui_ix, _)| *ui_ix == ix)
            })
            .collect();
        let has_work = turn.work.iter().any(|&ix| !is_hidden(&thread.items[ix]));
        if live || !has_work {
            // In progress: everything in order, the newest steps open.
            let mut ixs: Vec<usize> = turn.work.iter().chain(&visible_without_choice).copied().collect();
            ixs.sort_unstable();
            row = row.children(self.render_blocks(thread.id, chat_row, &thread.items, &ixs, first, live, cx));
        } else {
            // Done: the work folds under "Worked for …"; the answer stays.
            let key = (thread.id, turn.work[0]);
            let open = self.worked.contains(&key);
            row = row.child(
                div()
                    .id(("worked", turn.work[0]))
                    .when(!first, |this| this.mt(px(16.)))
                    .pb(px(6.))
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .border_b_1()
                    .border_color(theme.border)
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(|this| this.text_color(theme.foreground))
                    .child(worked_for(turn.ms))
                    .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).size(ICON))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.worked.remove(&key) {
                            this.worked.insert(key);
                        }
                        cx.notify();
                    })),
            );
            if open {
                row = row.children(self.render_blocks(thread.id, chat_row, &thread.items, &turn.work, false, false, cx));
            }
            row = row.children(self.render_blocks(thread.id, chat_row, &thread.items, &visible_without_choice, false, false, cx));
        }
        let can_resume = is_latest && !live && !self.s().running.contains(&thread.id);
        if !ui_card_items.is_empty() {
            let panel = cx.entity().downgrade();
            for (ix, segments) in &ui_card_items {
                for (seg_ix, seg) in segments.iter().enumerate() {
                    match seg {
                        MessageSegment::Markdown(md_text) => {
                            let md = bind_markdown_links(
                                self.chat_markdown_view(
                                    thread.id,
                                    chat_row,
                                    *ix,
                                    (seg_ix + 1).min(999) as u16,
                                    md_text,
                                    false,
                                    cx,
                                ),
                                panel.clone(),
                                machine.clone(),
                                workspace.clone(),
                            );
                            row = row.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .mt(layout::SPACE_3)
                                    .text_size(TEXT)
                                    .line_height(relative(1.6))
                                    .child(md),
                            );
                        }
                        MessageSegment::Card(card) => {
                            row = row.child(self.render_ui_card(
                                thread.id,
                                *ix,
                                seg_ix,
                                card,
                                can_resume,
                                next_user_text,
                                machine.as_deref(),
                                workspace.as_ref(),
                                window.as_deref_mut(),
                                cx,
                            ));
                        }
                    }
                }
            }
        }
        if let Some((ix, ref card)) = choice_card {
            let panel = cx.entity().downgrade();
            let render_md = |part: u16, md_text: &str, cx: &mut Context<Self>| {
                let md = bind_markdown_links(
                    self.chat_markdown_view(thread.id, chat_row, ix, part, md_text, false, cx),
                    panel.clone(),
                    machine.clone(),
                    workspace.clone(),
                );
                div()
                    .w_full()
                    .min_w_0()
                    .mt(layout::SPACE_3)
                    .text_size(TEXT)
                    .line_height(relative(1.6))
                    .child(md)
            };
            if !card.prefix_markdown.is_empty() {
                row = row.child(render_md(1000, &card.prefix_markdown, cx));
            }
            let top_gap = if !card.prefix_markdown.is_empty() || !visible_without_choice.is_empty() || has_work {
                layout::SPACE_3
            } else if first {
                px(0.)
            } else {
                layout::SPACE_3
            };
            row = row.child(
                div().mt(top_gap).child(self.render_choice_card(
                    thread.id,
                    ix,
                    card,
                    can_resume,
                    next_user_text,
                    cx,
                )),
            );
            if !card.suffix_markdown.is_empty() {
                row = row.child(render_md(1001, &card.suffix_markdown, cx));
            }
        }
        // Show file cards and image previews ONLY for files/images actually
        // generated or written during this turn — never for existing workspace
        // files merely read or referenced in the reply.
        // Deliverable file cards wait until the turn finishes (`!live`) so
        // in-progress edits aren't surfaced prematurely; inline generated
        // images (such as login QR codes) can still appear while running.
        let remote = machine.is_some();
        let end_at = turn.end.and_then(|ix| match thread.items.get(ix) {
            Some(ChatItem::TurnEnd { at, .. }) => *at,
            _ => None,
        });
        let scope = TurnGenerationScope::from_turn(&thread.items, &turn.work, end_at, turn.ms, live);
        let mut deliverables = Vec::new();
        let mut gallery_images = Vec::new();
        for &ix in &turn.work {
            if let Some(item) = thread.items.get(ix) {
                if !live {
                    collect_written_file_from_item(item, workspace.as_deref(), remote, &mut deliverables);
                }
                gallery_images.extend(generated_images(item));
            }
        }
        let mut script_images: Vec<AttachmentItem> = Vec::new();
        if !remote {
            let mut local_imgs = Vec::new();
            for &ix in &turn.visible {
                if let Some(ChatItem::Assistant(text)) = thread.items.get(ix) {
                    let text = without_control_lines(text);
                    let mut ignored_files = Vec::new();
                    extract_generated_links(
                        &text,
                        workspace.as_deref(),
                        scope,
                        &mut local_imgs,
                        if live { &mut ignored_files } else { &mut deliverables },
                    );
                }
            }
            local_imgs.retain(|p| !contains_file_path(&gallery_images, p, false));
            script_images.extend(local_imgs.into_iter().map(AttachmentItem::same));
        } else if let Some(ref device) = machine {
            let visible_texts: Vec<String> = turn
                .visible
                .iter()
                .filter_map(|&ix| match thread.items.get(ix) {
                    Some(ChatItem::Assistant(text)) => Some(without_control_lines(text).into_owned()),
                    _ => None,
                })
                .collect();
            let refs: Vec<&str> = visible_texts.iter().map(String::as_str).collect();
            self.collect_remote_generated_files(
                device,
                workspace.as_deref(),
                &refs,
                scope,
                &mut script_images,
                (!live).then_some(&mut deliverables),
                cx,
            );
            script_images.retain(|item| !contains_file_path(&gallery_images, &item.target, true));
        }
        let card_key = turn.visible.last().copied().or_else(|| turn.work.last().copied()).unwrap_or(0);
        if !script_images.is_empty() {
            row = row.child(
                div().mt(layout::SPACE_3).child(render_attachment_items(
                    "turn-generated-image",
                    card_key,
                    &script_images,
                    false,
                    (360., 260.),
                    machine.clone(),
                    cx.entity().downgrade(),
                    &theme,
                )),
            );
        }
        if !live && !deliverables.is_empty() {
            row = row.child(
                div().mt(layout::SPACE_3).child(render_file_cards(
                    "turn-file-card",
                    card_key,
                    &deliverables,
                    machine.clone(),
                    workspace.as_deref(),
                    cx.entity().downgrade(),
                    &theme,
                )),
            );
        }
        let connector_cards = extract_connector_cards(&thread.items, &turn.work);
        for (card_ix, card) in connector_cards.iter().enumerate() {
            if !card.avatar_url.is_empty() {
                self.ensure_connector_icon(&card.connector, &card.avatar_url, cx);
            }
            row = row.child(self.render_connector_card(
                thread.id,
                card_key,
                card_ix,
                card,
                machine.clone(),
                is_latest,
                can_resume,
                cx,
            ));
        }
        let automation_cards = extract_automation_setup_cards(&thread.items, &turn.work);
        for (card_ix, card) in automation_cards.iter().enumerate() {
            row = row.child(self.render_automation_setup_card(
                thread.id,
                card_key,
                card_ix,
                card,
                machine.clone(),
                can_resume,
                cx,
            ));
        }
        row
    }

    fn ensure_connector_icon(&self, name: &str, avatar_url: &str, cx: &Context<Self>) {
        if crate::connany::icon_image(name, cx.theme().is_dark()).is_some() {
            return;
        }
        if !self.connector_icon_fetches.borrow_mut().insert(name.to_string()) {
            return;
        }
        let item = (name.to_string(), avatar_url.to_string());
        cx.spawn(async move |this, cx| {
            let handle = crate::agl_bridge::runtime().spawn(crate::connany::fetch_missing_icons(vec![item]));
            if let Ok(fetched) = handle.await
                && fetched > 0
            {
                this.update(cx, |this, cx| {
                    this.connector_card_rev = this.connector_card_rev.wrapping_add(1);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn start_chat_connector_card(
        &mut self,
        thread_id: u64,
        card: ConnectorCardData,
        machine: Option<String>,
        is_latest: bool,
        cx: &mut Context<Self>,
    ) {
        cx.open_url(&card.connect_url);
        let session_id = card.session_id.clone();
        let connector = card.connector.clone();
        let title = card.title.clone();
        self.connector_card_states
            .insert(session_id.clone(), ConnectorCardStatus::Waiting);
        self.connector_card_rev = self.connector_card_rev.wrapping_add(1);
        cx.notify();

        cx.spawn(async move |this, cx| {
            for _ in 0..8 {
                let mut params = serde_json::json!({
                    "session_id": session_id,
                    "connector": connector,
                    "timeout_secs": 40,
                });
                if let Some(ref dev) = machine {
                    params["device"] = serde_json::json!(dev);
                }
                let waited = crate::desktop_devices::call::<serde_json::Value>("connectors.wait", params).await;
                let next_state = match waited {
                    Ok(res) => match res["status"].as_str().unwrap_or("") {
                        "connected" => Some(ConnectorCardStatus::Connected {
                            account: res["connection"]["account"].as_str().map(str::to_string),
                            add_url: res["add_url"]
                                .as_str()
                                .filter(|u| !u.is_empty())
                                .map(str::to_string),
                        }),
                        "expired" => Some(ConnectorCardStatus::Expired),
                        "failed" => Some(ConnectorCardStatus::Failed(
                            res["error_code"]
                                .as_str()
                                .unwrap_or("authorization failed")
                                .to_string(),
                        )),
                        _ => None,
                    },
                    Err(err) => Some(ConnectorCardStatus::Failed(format!("{err:#}"))),
                };
                if let Some(status) = next_state {
                    this.update(cx, |this, cx| {
                        // Do not overwrite if user explicitly cancelled unless now connected.
                        let cancelled = matches!(
                            this.connector_card_states.get(&session_id),
                            Some(ConnectorCardStatus::Cancelled)
                        );
                        let resume_prompt = match &status {
                            ConnectorCardStatus::Connected { account, add_url }
                                if is_latest && add_url.is_none() =>
                            {
                                Some(match account.as_deref().filter(|a| !a.is_empty()) {
                                    Some(acc) => tf(
                                        "I've connected {name} ({account}). Please continue.",
                                        &[("name", title.clone()), ("account", acc.to_string())],
                                    ),
                                    None => tf(
                                        "I've connected {name}. Please continue.",
                                        &[("name", title.clone())],
                                    ),
                                })
                            }
                            _ => None,
                        };
                        if !cancelled || matches!(status, ConnectorCardStatus::Connected { .. }) {
                            this.connector_card_states.insert(session_id.clone(), status);
                            this.connector_card_rev = this.connector_card_rev.wrapping_add(1);
                            cx.notify();
                        }
                        if let Some(prompt) = resume_prompt {
                            this.resume_thread_after_card(thread_id, prompt, cx);
                        }
                    })
                    .ok();
                    return;
                }
            }
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn render_connector_card(
        &self,
        thread_id: u64,
        turn_key: usize,
        card_ix: usize,
        card: &ConnectorCardData,
        machine: Option<String>,
        is_latest: bool,
        can_resume: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        // Prefer connected state from either the turn's wait tool or our live poll.
        let local_state = self.connector_card_states.get(&card.session_id).cloned();
        let status = match (&card.tool_status, &local_state) {
            (Some(s @ ConnectorCardStatus::Connected { .. }), _) => Some(s.clone()),
            (_, Some(s @ ConnectorCardStatus::Connected { .. })) => Some(s.clone()),
            (_, Some(s)) => Some(s.clone()),
            (Some(s), None) => Some(s.clone()),
            (None, None) => None,
        };

        let key = turn_key * 64 + card_ix;
        let card_for_connect = card.clone();
        let machine_for_connect = machine.clone();
        let sid_cancel = card.session_id.clone();

        let actions: AnyElement = match status {
            None => div()
                .pt_1()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    Button::new(("chat-connect-btn", key))
                        .primary()
                        .app_label(t("Connect"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_chat_connector_card(
                                thread_id,
                                card_for_connect.clone(),
                                machine_for_connect.clone(),
                                is_latest,
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new(("chat-connect-cancel", key))
                        .ghost()
                        .app_label(t("Cancel"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.connector_card_states
                                .insert(sid_cancel.clone(), ConnectorCardStatus::Cancelled);
                            this.connector_card_rev = this.connector_card_rev.wrapping_add(1);
                            if is_latest && this.s().running.contains(&thread_id) {
                                this.hub.update(cx, |hub, cx| hub.stop(thread_id, cx));
                            }
                            cx.notify();
                        })),
                )
                .into_any_element(),
            Some(ConnectorCardStatus::Waiting) => div()
                .pt_1()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    Button::new(("chat-connect-reopen", key))
                        .outline()
                        .app_label(t("Connect"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_chat_connector_card(
                                thread_id,
                                card_for_connect.clone(),
                                machine_for_connect.clone(),
                                is_latest,
                                cx,
                            );
                        })),
                )
                .child(
                    div()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(t("Waiting for browser…")),
                )
                .child(
                    Button::new(("chat-connect-cancel-wait", key))
                        .ghost()
                        .app_label(t("Cancel"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.connector_card_states
                                .insert(sid_cancel.clone(), ConnectorCardStatus::Cancelled);
                            this.connector_card_rev = this.connector_card_rev.wrapping_add(1);
                            if is_latest && this.s().running.contains(&thread_id) {
                                this.hub.update(cx, |hub, cx| hub.stop(thread_id, cx));
                            }
                            cx.notify();
                        })),
                )
                .into_any_element(),
            Some(ConnectorCardStatus::Connected { account, add_url }) => {
                let has_add_url = add_url.is_some();
                let title_for_continue = card.title.clone();
                div()
                    .pt_1()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::CircleCheck).size(ICON).text_color(theme.success))
                    .child(div().text_size(TEXT).text_color(theme.success).child(match account {
                        Some(acc) if !acc.is_empty() => tf(
                            "Connected ({account})",
                            &[("account", acc)],
                        ),
                        _ => tf("{name} connected.", &[("name", card.title.clone())]),
                    }))
                    .when_some(add_url, |row, url| {
                        row.child(
                            Button::new(("chat-connect-access", key))
                                .small()
                                .outline()
                                .app_icon(IconName::ExternalLink)
                                .app_label(t("Grant access"))
                                .on_click(move |_, _, cx| cx.open_url(&url)),
                        )
                    })
                    .when(has_add_url && can_resume, |row| {
                        row.child(
                            Button::new(("chat-connect-continue", key))
                                .small()
                                .primary()
                                .app_label(t("Continue"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let prompt = tf(
                                        "I've granted access for {name}. Please continue.",
                                        &[("name", title_for_continue.clone())],
                                    );
                                    this.resume_thread_after_card(thread_id, prompt, cx);
                                })),
                        )
                    })
                    .into_any_element()
            }
            Some(ConnectorCardStatus::Cancelled) => div()
                .pt_1()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(t("Cancelled"))
                .into_any_element(),
            Some(ConnectorCardStatus::Expired) => div()
                .pt_1()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(t("Authorization link expired."))
                .into_any_element(),
            Some(ConnectorCardStatus::Failed(err)) => div()
                .pt_1()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(div().text_size(TEXT).text_color(theme.danger).child(err))
                .child(
                    Button::new(("chat-connect-retry", key))
                        .small()
                        .outline()
                        .app_label(t("Retry"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_chat_connector_card(
                                thread_id,
                                card_for_connect.clone(),
                                machine_for_connect.clone(),
                                is_latest,
                                cx,
                            );
                        })),
                )
                .into_any_element(),
        };

        div()
            .mt(layout::SPACE_3)
            .max_w(px(460.))
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .p_4()
            .flex()
            .items_start()
            .gap_3p5()
            .child(crate::settings::render_connector_avatar(
                &card.connector,
                &card.title,
                px(40.),
                px(22.),
                cx,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .text_size(TEXT)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(tf("Connect {name}", &[("name", card.title.clone())])),
                    )
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .line_height(relative(1.5))
                            .child(tf(
                                "The agent needs your {name} account to continue. Your account belongs only to you and is only used in your conversations.",
                                &[("name", card.title.clone())],
                            )),
                    )
                    .child(actions),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_automation_setup_card(
        &self,
        thread_id: u64,
        turn_key: usize,
        card_ix: usize,
        card: &AutomationSetupCard,
        machine: Option<String>,
        can_resume: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let key = turn_key * 64 + card_ix;
        let machine_for_settings = machine.clone();

        let (icon, title, body, actions): (IconName, String, String, AnyElement) = match card {
            AutomationSetupCard::MacOsPermissions {
                missing_accessibility,
                missing_screen_recording,
            } => {
                let mut missing = Vec::new();
                if *missing_accessibility {
                    missing.push(t("Accessibility").to_string());
                }
                if *missing_screen_recording {
                    missing.push(t("Screen Recording").to_string());
                }
                let body = tf(
                    "Grant {permissions} in Settings → Automation so CodeAny can inspect and control desktop apps.",
                    &[("permissions", missing.join(" / "))],
                );
                let btns = div()
                    .pt_1()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new(("chat-auto-settings", key))
                            .primary()
                            .app_label(t("Open Automation Settings"))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(AgentPanelEvent::OpenAutomationSettings(
                                    machine_for_settings.clone(),
                                ));
                            })),
                    )
                    .when(can_resume, |row| {
                        row.child(
                            Button::new(("chat-auto-perm-continue", key))
                                .outline()
                                .app_label(t("Continue"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.resume_thread_after_card(
                                        thread_id,
                                        t("I've granted the required permissions. Please continue.").to_string(),
                                        cx,
                                    );
                                })),
                        )
                    });
                (
                    IconName::Monitor,
                    t("macOS Permissions Required").to_string(),
                    body,
                    btns.into_any_element(),
                )
            }
            AutomationSetupCard::ComputerUseDisabled => {
                let btns = div()
                    .pt_1()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new(("chat-auto-cu-settings", key))
                            .primary()
                            .app_label(t("Open Automation Settings"))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(AgentPanelEvent::OpenAutomationSettings(
                                    machine_for_settings.clone(),
                                ));
                            })),
                    )
                    .when(can_resume, |row| {
                        row.child(
                            Button::new(("chat-auto-cu-continue", key))
                                .outline()
                                .app_label(t("Continue"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.resume_thread_after_card(
                                        thread_id,
                                        t("I've enabled Computer Use. Please continue.").to_string(),
                                        cx,
                                    );
                                })),
                        )
                    });
                (
                    IconName::Monitor,
                    t("Computer Use is Off").to_string(),
                    t("Turn on Computer Use and grant macOS permissions in Settings → Automation so agents can operate apps on this Mac.")
                        .to_string(),
                    btns.into_any_element(),
                )
            }
            AutomationSetupCard::BrowserSetupRequired { extension_connected } => {
                let mut btns = div().pt_1().flex().flex_wrap().items_center().gap_2();
                if *extension_connected {
                    let machine_enable = machine.clone();
                    btns = btns.child(
                        Button::new(("chat-auto-enable-browser", key))
                            .primary()
                            .app_label(t("Enable Browser Use"))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                let dev = machine_enable.clone();
                                cx.spawn(async move |this, cx| {
                                    let res = crate::agl_bridge::runtime()
                                        .spawn_blocking(move || {
                                            codeany_core::device_cli::call(
                                                dev.as_deref(),
                                                "automation.config",
                                                serde_json::json!({ "browser_use_enabled": true }),
                                            )
                                        })
                                        .await;
                                    if matches!(res, Ok(Ok(_))) && can_resume {
                                        this.update(cx, |this, cx| {
                                            this.resume_thread_after_card(
                                                thread_id,
                                                t("I've enabled Browser Use. Please continue.").to_string(),
                                                cx,
                                            );
                                        })
                                        .ok();
                                    }
                                })
                                .detach();
                            })),
                    );
                }
                let settings_btn = Button::new(("chat-auto-browser-settings", key))
                    .app_label(t("Open Automation Settings"))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(AgentPanelEvent::OpenAutomationSettings(
                            machine_for_settings.clone(),
                        ));
                    }));
                btns = btns.child(if *extension_connected {
                    settings_btn.outline()
                } else {
                    settings_btn.primary()
                });
                if !*extension_connected && can_resume {
                    btns = btns.child(
                        Button::new(("chat-auto-browser-continue", key))
                            .outline()
                            .app_label(t("Continue"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.resume_thread_after_card(
                                    thread_id,
                                    t("I've configured Browser Use. Please continue.").to_string(),
                                    cx,
                                );
                            })),
                    );
                }
                let (title, body) = if *extension_connected {
                    (
                        t("Browser Use is Off").to_string(),
                        t("The CodeAny Browser Extension is connected. Turn on Browser Use in Settings → Automation to let agents operate Chrome.").to_string(),
                    )
                } else {
                    (
                        t("Browser Extension Setup Required").to_string(),
                        t("Install and connect the CodeAny Browser Extension (or enable Headless Browser) in Settings → Automation.").to_string(),
                    )
                };
                (
                    IconName::Globe,
                    title,
                    body,
                    btns.into_any_element(),
                )
            }
        };

        div()
            .mt(layout::SPACE_3)
            .max_w(px(500.))
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .p_4()
            .flex()
            .items_start()
            .gap_3p5()
            .child(
                div()
                    .size(px(40.))
                    .rounded_lg()
                    .bg(theme.secondary.opacity(0.6))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(icon).size(px(20.)).text_color(theme.foreground)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .text_size(TEXT)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .line_height(relative(1.5))
                            .child(body),
                    )
                    .child(actions),
            )
            .into_any_element()
    }

    fn cached_remote_bot_workspace(&self, machine: &str, bot: &str) -> Option<PathBuf> {
        match self
            .remote_bot_workspaces
            .borrow()
            .get(&(machine.to_string(), bot.to_string()))
        {
            Some(RemoteLookup::Ready(dir)) => dir.clone(),
            _ => None,
        }
    }

    /// Return the cached default workspace for a remote bot, kicking off an
    /// async lookup via `agl_bridge` on first access.
    pub(super) fn resolve_remote_bot_workspace(
        &self,
        machine: &str,
        bot: &str,
        cx: &Context<Self>,
    ) -> Option<PathBuf> {
        let key = (machine.to_string(), bot.to_string());
        if let Some(entry) = self.remote_bot_workspaces.borrow().get(&key) {
            return match entry {
                RemoteLookup::Ready(dir) => dir.clone(),
                RemoteLookup::Pending => None,
            };
        }
        self.remote_bot_workspaces
            .borrow_mut()
            .insert(key.clone(), RemoteLookup::Pending);
        let machine_owned = machine.to_string();
        let bot_owned = bot.to_string();
        cx.spawn(async move |this, cx| {
            let result = agl_bridge::backend(Some(&machine_owned))
                .bot_workspace(&bot_owned)
                .await
                .ok();
            this.update(cx, |this, cx| {
                this.remote_bot_workspaces
                    .borrow_mut()
                    .insert(key, RemoteLookup::Ready(result));
                this.remote_probe_rev = this.remote_probe_rev.wrapping_add(1);
                cx.notify();
            })
            .ok();
        })
        .detach();
        None
    }

    /// Resolve message attachment paths for rendering: local paths (including
    /// pending uploads before sending) render directly; remote image paths that
    /// only exist on `machine` are fetched into the local preview cache so
    /// thumbnails display cleanly while clicks still target the remote file.
    pub(super) fn resolve_attachment_items(
        &self,
        paths: &[PathBuf],
        machine: Option<&str>,
        cx: &Context<Self>,
    ) -> Vec<AttachmentItem> {
        let mut items = Vec::with_capacity(paths.len());
        for path in paths {
            if let Some(device) = machine
                && is_image_path(path)
                && !path.is_file()
            {
                if let Some(cached) = self.resolve_remote_image_preview(device, path, cx) {
                    items.push(AttachmentItem {
                        display: cached,
                        target: path.clone(),
                    });
                } else {
                    items.push(AttachmentItem {
                        display: PathBuf::new(),
                        target: path.clone(),
                    });
                }
            } else {
                items.push(AttachmentItem::same(path.clone()));
            }
        }
        items
    }

    /// Resolve a remote image path into a locally cached temp file so chat
    /// bubbles can render remote generated images (such as QR codes) inline.
    pub(super) fn resolve_remote_image_preview(
        &self,
        machine: &str,
        remote_path: &std::path::Path,
        cx: &Context<Self>,
    ) -> Option<PathBuf> {
        let key = (machine.to_string(), remote_path.to_path_buf());
        if let Some(entry) = self.remote_image_previews.borrow().get(&key) {
            return match entry {
                RemoteLookup::Ready(local) => local.clone(),
                RemoteLookup::Pending => None,
            };
        }
        self.remote_image_previews
            .borrow_mut()
            .insert(key.clone(), RemoteLookup::Pending);
        let machine_owned = machine.to_string();
        let path_owned = remote_path.to_path_buf();
        cx.spawn(async move |this, cx| {
            let cached = cx
                .background_executor()
                .spawn(async move {
                    crate::surfaces::preview::fetch_remote_image_to_cache(&machine_owned, &path_owned)
                })
                .await;
            this.update(cx, |this, cx| {
                this.remote_image_previews
                    .borrow_mut()
                    .insert(key, RemoteLookup::Ready(cached));
                this.remote_probe_rev = this.remote_probe_rev.wrapping_add(1);
                cx.notify();
            })
            .ok();
        })
        .detach();
        None
    }

    /// Check linked files in a remote mutating turn against cached remote
    /// mtimes, spawning one batched background `stat` probe for uncached paths.
    /// Remote generated images are fetched to local cache for inline display;
    /// non-image files (and images still downloading) appear as file cards.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn collect_remote_generated_files(
        &self,
        machine: &str,
        workspace: Option<&std::path::Path>,
        texts: &[&str],
        scope: TurnGenerationScope,
        images_out: &mut Vec<AttachmentItem>,
        mut files_out: Option<&mut Vec<PathBuf>>,
        cx: &Context<Self>,
    ) {
        let include_deliverables = files_out.is_some();
        let mut candidates = Vec::new();
        for text in texts {
            extract_remote_link_candidates(text, workspace, &mut candidates);
        }
        if !include_deliverables {
            candidates.retain(|p| is_image_path(p));
        }
        if candidates.is_empty() {
            return;
        }
        let allow_mtime_probe = scope.has_mutating_tool && scope.window.is_some();
        let mut to_probe = Vec::new();
        let mut confirmed_images = Vec::new();
        {
            let mut cache = self.remote_file_mtimes.borrow_mut();
            for path in candidates {
                let already_in_files = files_out
                    .as_deref()
                    .is_some_and(|files| contains_file_path(files, &path, true));
                if already_in_files
                    || images_out
                        .iter()
                        .any(|item| crate::paths::same_remote_path(&item.target, &path))
                {
                    continue;
                }
                if is_thread_produced_file(&path, true) {
                    if is_image_path(&path) {
                        confirmed_images.push(path);
                    } else if let Some(files) = files_out.as_deref_mut()
                        && is_deliverable_extension(&path)
                    {
                        push_unique_file(files, path, true);
                    }
                    continue;
                }
                if !allow_mtime_probe {
                    continue;
                }
                let key = (machine.to_string(), path.clone());
                match cache.get(&key) {
                    Some(RemoteLookup::Ready(Some(mtime))) => {
                        if scope.matches_mtime(*mtime) {
                            if is_image_path(&path) {
                                confirmed_images.push(path);
                            } else if let Some(files) = files_out.as_deref_mut()
                                && is_deliverable_extension(&path)
                            {
                                push_unique_file(files, path, true);
                            }
                        }
                    }
                    Some(RemoteLookup::Ready(None)) | Some(RemoteLookup::Pending) => {}
                    None => {
                        cache.insert(key, RemoteLookup::Pending);
                        to_probe.push(path);
                    }
                }
            }
        }
        for remote_img in confirmed_images {
            if let Some(local_cached) = self.resolve_remote_image_preview(machine, &remote_img, cx) {
                if !images_out
                    .iter()
                    .any(|item| crate::paths::same_remote_path(&item.target, &remote_img))
                {
                    images_out.push(AttachmentItem {
                        display: local_cached,
                        target: remote_img,
                    });
                }
            } else if let Some(files) = files_out.as_deref_mut() {
                // Keep a clickable card while the remote image downloads (or if too large).
                push_unique_file(files, remote_img, true);
            }
        }
        if to_probe.is_empty() {
            return;
        }
        let machine_owned = machine.to_string();
        cx.spawn(async move |this, cx| {
            let probed = cx
                .background_executor()
                .spawn({
                    let machine = machine_owned.clone();
                    let paths = to_probe.clone();
                    async move { probe_remote_mtimes(&machine, &paths) }
                })
                .await;
            this.update(cx, |this, cx| {
                {
                    let mut cache = this.remote_file_mtimes.borrow_mut();
                    for (path, mtime) in to_probe.into_iter().zip(probed) {
                        cache.insert((machine_owned.clone(), path), RemoteLookup::Ready(mtime));
                    }
                }
                this.remote_probe_rev = this.remote_probe_rev.wrapping_add(1);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The device and working folder for `thread_id`, handling project
    /// worktrees, remote threads, bot chats, and member threads.
    pub(super) fn thread_location(&self, thread_id: u64) -> (Option<String>, Option<PathBuf>) {
        let shared = self.s();
        let Some(thread) = shared.thread(thread_id) else {
            return (self.machine.clone(), self.project.clone());
        };
        let machine = thread.machine.clone();
        let dir = if let Some(chat_id) = thread.member_of {
            let chat = shared.thread(chat_id);
            match &thread.project {
                Some(project) => Some(
                    thread
                        .worktree
                        .as_ref()
                        .map_or_else(|| project.clone(), |w| w.dir_for(project)),
                ),
                None => chat.and_then(|c| {
                    if machine.is_none() {
                        c.chat_workspace()
                    } else {
                        c.group
                            .as_ref()
                            .and_then(|g| g.folder.clone())
                            .or_else(|| c.project.clone())
                            .or_else(|| {
                                let m = machine.as_deref()?;
                                let bot = c.bot.as_deref()?;
                                self.cached_remote_bot_workspace(m, bot)
                            })
                    }
                }),
            }
        } else if thread.group.is_some() {
            if machine.is_none() {
                thread.chat_workspace()
            } else {
                thread
                    .group
                    .as_ref()
                    .and_then(|g| g.folder.clone())
                    .or_else(|| thread.project.clone())
                    .or_else(|| {
                        let m = machine.as_deref()?;
                        let bot = thread.bot.as_deref()?;
                        self.cached_remote_bot_workspace(m, bot)
                    })
            }
        } else {
            thread
                .project
                .as_ref()
                .map(|project| {
                    thread
                        .worktree
                        .as_ref()
                        .map_or_else(|| project.clone(), |w| w.dir_for(project))
                })
                .or_else(|| (machine.is_none()).then(|| self.project.clone()).flatten())
        };
        (machine, dir)
    }

    fn request_remote_thread(&self, id: u64, force_touch: bool) {
        let should_call = {
            let mut s = self.sm();
            let unloaded_members: Vec<u64> = if s.thread(id).is_some_and(|t| t.machine.is_some() && t.group.is_some()) {
                s.store
                    .threads
                    .iter()
                    .filter(|t| {
                        t.member_of == Some(id)
                            && s.unloaded_remote.contains_key(&t.id)
                            && !s.loading_remote.contains(&t.id)
                            && (force_touch || !s.load_errors.contains_key(&t.id))
                    })
                    .map(|t| t.id)
                    .collect()
            } else {
                Vec::new()
            };
            if !unloaded_members.is_empty() {
                for member in unloaded_members {
                    s.load_errors.remove(&member);
                    s.loading_remote.insert(member);
                }
                true
            } else if s.is_remote_unloaded(id) {
                if s.loading_remote.contains(&id) {
                    false
                } else if force_touch || !s.load_errors.contains_key(&id) {
                    s.load_errors.remove(&id);
                    s.loading_remote.insert(id);
                    true
                } else {
                    false
                }
            } else {
                force_touch && s.thread(id).is_some_and(|t| t.machine.is_some())
            }
        };
        if should_call {
            let _ = crate::desktop_core::client::action(crate::desktop_core::Action::LoadThread(id));
        }
    }

    fn render_remote_loading(&self, id: u64, error: Option<String>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (icon, title, detail) = match error {
            Some(err) => (IconName::TriangleAlert, t("Could not load conversation").to_string(), Some(err)),
            None => (IconName::Loader, t("Loading…").to_string(), None),
        };
        let has_error = detail.is_some();
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .pb(px(64.))
            .px_6()
            .gap(layout::SPACE_2)
            .bg(theme.background)
            .text_center()
            .child(Icon::new(icon).size(px(28.)).text_color(theme.muted_foreground))
            .child(div().text_size(rems(1.1)).font_weight(FontWeight::MEDIUM).child(title))
            .when_some(detail, |this, detail| {
                this.child(
                    div()
                        .max_w(px(420.))
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(detail),
                )
            })
            .when(has_error, |this| {
                this.child(
                    div().pt(layout::SPACE_2).child(
                        Button::new("retry-remote-load")
                            .primary()
                            .small()
                            .app_label(t("Retry"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.hub.update(cx, |hub, cx| hub.load_remote_thread(id, cx));
                            })),
                    ),
                )
            })
            .into_any_element()
    }

    /// A new thread: one heading and the composer; the project and the rest
    /// are picked in the bar under it.
    /// The workspace's device, as it is reached now: a device reached
    /// another way (a direct link, the relay) goes by another id, and the
    /// workspace moves to it.
    fn follow_workspace_device(&mut self) {
        let device = self
            .s()
            .store
            .workspaces
            .iter()
            .find(|w| Some(&w.id) == self.workspace.as_ref())
            .map(|w| w.device.clone());
        if let Some(device) = device
            && device != self.machine
        {
            self.machine = device;
        }
    }

    /// How the workspace's device can be reached, when it is another
    /// CodeAny device (what lives there shows only while it is connected).
    fn device_reach(&self) -> Option<(String, crate::live::Reach)> {
        let machine = self.machine.clone().filter(|m| !crate::ssh::is_ssh(m) || crate::ssh::keeps_own(m))?;
        let reach = crate::desktop_core::client::reach(&machine);
        Some((machine, reach))
    }

    /// In place of the workspace's conversations while its device is not
    /// connected: nothing of it is kept here to show instead.
    fn render_device_notice(&self, compact: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        use crate::live::Reach;
        let (machine, reach) = self.device_reach()?;
        let fallback = self
            .s()
            .store
            .workspaces
            .iter()
            .find(|w| Some(&w.id) == self.workspace.as_ref())
            .and_then(|w| w.device_name.clone());
        let name = self.machine_name(&machine, fallback.as_deref());
        let (icon, title, detail) = match reach {
            Reach::Connected => return None,
            Reach::Connecting => (IconName::Loader, tf("Connecting to {name}…", &[("name", name)]), None),
            Reach::Outdated => (
                IconName::TriangleAlert,
                tf("{name} needs a newer CodeAny", &[("name", name.clone())]),
                Some(tf("Update CodeAny on {name} to see its conversations here.", &[("name", name)])),
            ),
            Reach::Unavailable => (
                IconName::Monitor,
                tf("{name} is unavailable", &[("name", name)]),
                Some(t("Its conversations show here while it is online and connected.").to_string()),
            ),
        };
        let theme = cx.theme().clone();
        Some(
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .when(compact, |this| this.pt(px(48.)))
                .when(!compact, |this| this.justify_center().pb(px(64.)).bg(theme.background))
                .px_6()
                .gap(layout::SPACE_2)
                .text_center()
                .child(Icon::new(icon).size(if compact { px(20.) } else { px(28.) }).text_color(theme.muted_foreground))
                .child(
                    div()
                        .text_size(if compact { TEXT } else { rems(1.25) })
                        .font_weight(FontWeight::MEDIUM)
                        .child(title),
                )
                .when_some(detail, |this, detail| {
                    this.child(div().text_size(TEXT).text_color(theme.muted_foreground).child(detail))
                })
                .into_any_element(),
        )
    }

    fn render_empty(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.follow_workspace_device();
        if let Some(notice) = self.render_device_notice(false, cx) {
            return notice;
        }
        let theme = cx.theme().clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px_6()
            .pb(px(64.))
            .bg(theme.background)
            .child(
                div()
                    .text_size(rems(2.25))
                    .line_height(rems(2.75))
                    .font_weight(FontWeight::MEDIUM)
                    .text_center()
                    .child(t("What should we work on?")),
            )
            .child(
                div()
                    .mt(px(28.))
                    .w_full()
                    .when_some(crate::style::composer_max(cx), |d, w| d.max_w(w))
                    .child(self.composer_view.clone()),
            )
            .into_any_element()
    }

    fn render_item(
        &self,
        thread_id: u64,
        ix: usize,
        item: &ChatItem,
        streaming: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.render_item_in_row(thread_id, None, ix, item, streaming, cx)
    }

    fn render_item_in_row(
        &self,
        thread_id: u64,
        chat_row: Option<usize>,
        ix: usize,
        item: &ChatItem,
        streaming: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let key = (thread_id, ix);
        let expanded = self.expanded.contains(&key);
        match item {
            ChatItem::User(message) => div()
                .group("user-message")
                .flex()
                .flex_col()
                .items_end()
                .gap(layout::SPACE_2)
                // Where a new session or scheduled task run starts.
                .when_some(
                    {
                        let time = message.at.filter(|&at| at > 0).map(clock_time).filter(|s| !s.is_empty());
                        if message.fresh {
                            Some(match time {
                                Some(time) => format!("{} · {time}", t("New session")),
                                None => t("New session").to_string(),
                            })
                        } else if message.task.is_some() {
                            time
                        } else {
                            None
                        }
                    },
                    |this, label| {
                        this.child(
                            div()
                                .w_full()
                                .mb(layout::SPACE_2)
                                .flex()
                                .items_center()
                                .gap(layout::SPACE_3)
                                .text_size(TEXT)
                                .text_color(theme.muted_foreground)
                                .child(div().flex_1().h(px(1.)).bg(theme.border))
                                .child(label)
                                .child(div().flex_1().h(px(1.)).bg(theme.border)),
                        )
                    },
                )
                // Sent by a scheduled task, which a click opens.
                .when_some(message.task.clone(), |this, task| {
                    let title = self.s().store.tasks.iter().find(|t| t.id == task).map(|t| t.title.clone());
                    this.child(
                        div()
                            .id(("user-task", ix))
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .cursor_pointer()
                            .hover(|this| this.text_color(theme.foreground))
                            .child(Icon::new(IconName::CalendarClock).size(ICON))
                            .child(match title {
                                Some(title) => tf("Scheduled task · {title}", &[("title", title)]),
                                None => t("Scheduled task (deleted)").to_string(),
                            })
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(AgentPanelEvent::OpenTask(task.clone())))),
                    )
                })
                .when(!message.images.is_empty(), |this| {
                    let (machine, _) = self.thread_location(thread_id);
                    let resolved = self.resolve_attachment_items(&message.images, machine.as_deref(), cx);
                    this.child(render_attachment_items(
                        "user-image",
                        ix,
                        &resolved,
                        true,
                        (360., 260.),
                        machine,
                        cx.entity().downgrade(),
                        &theme,
                    ))
                })
                .when(!message.text.is_empty(), |this| {
                    this.child(
                        div()
                            .max_w(relative(0.82))
                            .px(layout::SPACE_4)
                            .py(layout::SPACE_3)
                            .rounded(layout::BUBBLE_RADIUS)
                            .bg(theme.secondary)
                            .text_size(TEXT)
                            .line_height(relative(1.6))
                            .child(gpui_kit::base::SelectableText::new(
                                ("user-message", thread_id.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ ix as u64),
                                message.text.clone(),
                            )),
                    )
                })
                // Copy and resend, shown while the pointer is over the message.
                .when(!message.text.is_empty() || !message.images.is_empty(), |this| {
                    let copied = self.copied == Some((thread_id, ix));
                    let text = message.text.clone();
                    let message = message.clone();
                    this.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_1)
                            .invisible()
                            .group_hover("user-message", |this| this.visible())
                            .when(!text.is_empty(), |this| {
                                this.child(
                                    Button::new(("copy-user-message", ix))
                                        .ghost()
                                        .small()
                                        .text_color(theme.muted_foreground)
                                        .app_icon(if copied { IconName::Check } else { IconName::Copy })
                                        .accessibility_label(t("Copy"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                                            this.copied = Some((thread_id, ix));
                                            cx.notify();
                                        }))
                                        .app_tooltip(t("Copy")),
                                )
                            })
                            .child(
                                Button::new(("resend-user-message", ix))
                                    .ghost()
                                    .small()
                                    .text_color(theme.muted_foreground)
                                    .app_icon(IconName::RotateCcw)
                                    .accessibility_label(t("Resend"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let (machine, _) = this.thread_location(thread_id);
                                        this.attachments.clone_from(&message.images);
                                        this.remote_attachments.clear();
                                        if let Some(device) = machine {
                                            for path in &this.attachments {
                                                this.remote_attachments.insert(path.clone(), device.clone());
                                            }
                                        }
                                        this.composer.update(cx, |composer, cx| {
                                            composer.set_value(message.text.clone(), window, cx);
                                            composer.focus(window, cx);
                                        });
                                        cx.notify();
                                    }))
                                    .app_tooltip(t("Resend")),
                            ),
                    )
                })
                .into_any_element(),
            // Saved before errors like this were caught when the turn ended.
            ChatItem::Assistant(text) if crate::threads::provider_error(text).is_some() => {
                let message = crate::threads::provider_error(text).unwrap_or_default();
                self.render_item(thread_id, ix, &ChatItem::Error(message), false, cx)
            }
            ChatItem::Assistant(text) => {
                let text = without_control_lines(text);
                if text.trim().is_empty() {
                    return div().into_any_element();
                }
                let (machine, workspace) = self.thread_location(thread_id);
                let panel = cx.entity().downgrade();
                let md = bind_markdown_links(
                    self.chat_markdown_view(thread_id, chat_row, ix, 0, &text, streaming, cx),
                    panel,
                    machine,
                    workspace,
                );
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(TEXT)
                    .line_height(relative(1.6))
                    .child(md)
                    .into_any_element()
            }
            ChatItem::Thinking(text) => {
                let preview = thinking_preview(text, streaming);
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id(("thinking", ix))
                            .h(layout::CONTROL)
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_2)
                            .rounded_md()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .cursor_pointer()
                            .hover(|this| this.text_color(theme.foreground))
                            .child(Icon::new(IconName::Brain).size(ICON).flex_none())
                            .child(div().flex_none().child(t("Thought")))
                            .when(!expanded, |this| {
                                this.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .text_color(theme.muted_foreground.opacity(0.7))
                                        .child(preview),
                                )
                            })
                            .when(streaming, |this| {
                                this.child(Spinner::new().with_size(crate::style::size::icon_pixels(cx)))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_expanded(key, cx))),
                    )
                    .when(expanded, |this| {
                        this.child(
                            div()
                                .ml(px(7.))
                                .my_1()
                                .pl(layout::SPACE_4)
                                .border_l_1()
                                .border_color(theme.border)
                                .text_size(TEXT)
                                .line_height(relative(1.55))
                                .text_color(theme.muted_foreground)
                                .child(text.clone()),
                        )
                    })
                    .into_any_element()
            }
            ChatItem::Tool {
                title,
                detail,
                path,
                output,
                status,
                code,
                images,
                ..
            } => {
                let running = *status == ToolStatus::Running;
                let shared = self.s();
                let on = shared.thread(thread_id);
                let machine = on.and_then(|t| t.machine.clone());
                let remote = machine.is_some();
                let member_root = on.and_then(|member| {
                    let chat = shared.thread(member.member_of?)?;
                    match &member.project {
                        Some(project) => Some(member.worktree.as_ref().map_or_else(|| project.clone(), |w| w.dir_for(project))),
                        None => chat.chat_workspace(),
                    }
                });
                let base = match on {
                    Some(t) if remote => t.project.as_deref(),
                    _ => member_root.as_deref().or(self.project.as_deref()),
                };
                let (canonical_title, canonical_detail) = canonical_tool(title, detail.as_deref());
                let (icon, text) = tool_line(canonical_title, canonical_detail, running, base);
                let code = code.as_ref().or_else(|| title.contains('\n').then_some(title));
                let has_output = output.as_ref().is_some_and(|o| !o.trim().is_empty())
                    || code.is_some()
                    || !images.is_empty();
                let inferred_path = path.clone().or_else(|| {
                    matches!(canonical_title, "Read" | "Edit" | "View image")
                        .then_some(canonical_detail)
                        .flatten()
                        .map(PathBuf::from)
                });
                let path = inferred_path.as_ref().map(|p| {
                    if let Some(root) = base {
                        crate::paths::remote_resolve(root, p)
                    } else {
                        p.clone()
                    }
                });
                let generated = canonical_title == "Generate image";
                let images = if generated { generated_images(item) } else { images.clone() };
                let shots = images.len();
                let tool_machine = machine.clone();
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id(("tool", ix))
                            .min_w_0()
                            .h(layout::CONTROL)
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_2)
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .when(has_output || path.is_some(), |this| {
                                this.cursor_pointer().hover(|this| this.text_color(theme.foreground))
                            })
                            .when(has_output, |this| {
                                this.on_click(cx.listener(move |this, _, _, cx| this.toggle_expanded(key, cx)))
                            })
                            .when(!has_output && path.is_some(), |this| {
                                let path = path.clone().unwrap();
                                let machine = tool_machine.clone();
                                this.on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(AgentPanelEvent::OpenFile {
                                        machine: machine.clone(),
                                        path: path.clone(),
                                    })
                                }))
                            })
                            .child(Icon::new(icon).size(ICON).flex_none())
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .child(text),
                            )
                            .when(shots > 0 && !expanded && !generated, |this| {
                                this.child(
                                    Icon::new(IconName::Image)
                                        .size(ICON)
                                        .flex_none()
                                        .text_color(theme.muted_foreground.opacity(0.7)),
                                )
                            })
                            .when(running, |this| this.child(Spinner::new().with_size(crate::style::size::icon_pixels(cx))))
                            .when(*status == ToolStatus::Failed, |this| {
                                // A command that exits non-zero is usually an
                                // agent looking around (`git status` outside a
                                // repo, a glob with no match): worth a note, not
                                // an alarm. Other tools failing is.
                                let command = canonical_title == "Run";
                                this.child(
                                    div()
                                        .flex_none()
                                        .text_size(TEXT)
                                        .text_color(if command { theme.muted_foreground } else { theme.danger })
                                        .child(if command { t("non-zero exit") } else { t("failed") }),
                                )
                            }),
                    )
                    .when(expanded && has_output, |this| {
                        this.child(
                            div()
                                .id(("tool-output", ix))
                                .my_1()
                                .max_h(px(260.))
                                .overflow_y_scroll()
                                .px_3()
                                .py_2()
                                .rounded(layout::RADIUS)
                                // Detail, not content: a faint panel, flush with the line above.
                                .bg(theme.secondary.opacity(0.45))
                                .border_1()
                                .border_color(theme.border.opacity(0.5))
                                .font_family(theme.mono_font_family.clone())
                                .text_size(TEXT)
                                .line_height(relative(1.5))
                                .text_color(theme.foreground.opacity(0.75))
                                .when_some(code.cloned(), |this, code| {
                                    this.child(div().text_color(theme.foreground).child(code))
                                        .when(output.is_some(), |this| {
                                            this.child(div().my_2().h(px(1.)).bg(theme.border))
                                        })
                                })
                                // Output ends with a newline; drawn as is, it leaves a blank line.
                                .child(output.as_deref().unwrap_or_default().trim_end().to_string()),
                        )
                    })
                    .when((expanded || generated) && !images.is_empty(), |this| {
                        let img_panel = cx.entity().downgrade();
                        let img_machine = machine.clone();
                        let resolved_images = self.resolve_attachment_items(&images, machine.as_deref(), cx);
                        this.child(
                            div()
                                .my_1()
                                .flex()
                                .flex_wrap()
                                .gap(layout::SPACE_2)
                                .children(resolved_images.into_iter().enumerate().map(|(n, item)| {
                                    let open_path = item.target.clone();
                                    let panel = img_panel.clone();
                                    let machine = img_machine.clone();
                                    let has_pixels = is_image_path(&item.display);
                                    let thumbnail = div()
                                        .id(("tool-image", ix * 64 + n))
                                        .max_w(px(360.))
                                        .rounded(layout::RADIUS)
                                        .overflow_hidden()
                                        .border_1()
                                        .border_color(theme.border)
                                        .cursor_pointer()
                                        .when(has_pixels, |el| {
                                            el.child(
                                                img(item.display.clone())
                                                    .max_w(px(360.))
                                                    .max_h(px(if generated { 360. } else { 220. })),
                                            )
                                        })
                                        .when(!has_pixels, |el| {
                                            el.h(px(32.))
                                                .px(px(10.))
                                                .bg(theme.secondary)
                                                .flex()
                                                .items_center()
                                                .child(file_label(&item.target, &theme))
                                        })
                                        .on_click(move |_, _, cx| {
                                            let _ = panel.update(cx, |_, cx| {
                                                cx.emit(AgentPanelEvent::OpenFile {
                                                    machine: machine.clone(),
                                                    path: open_path.clone(),
                                                });
                                            });
                                        });
                                    if has_pixels {
                                        thumbnail.context_menu(copy_image_menu(item.display)).into_any_element()
                                    } else {
                                        thumbnail.into_any_element()
                                    }
                                })),
                        )
                    })
                    .into_any_element()
            }
            ChatItem::TurnEnd { .. } => div().into_any_element(),
            ChatItem::Question {
                request_id,
                questions,
                answers,
                resolved_by,
            } => self.render_native_question_card(
                thread_id,
                ix,
                request_id,
                questions,
                answers.as_ref(),
                resolved_by.as_deref(),
                cx,
            ),
            ChatItem::Approval {
                request_id,
                title,
                detail,
                options,
                decision,
            } => match decision {
                Some(decision) => {
                    // Only a refusal is worth a line; an approval shows in the tool itself.
                    let (label, color) = match decision.as_str() {
                        "deny" => (t("Denied"), theme.danger),
                        _ => (t("Allowed"), theme.success),
                    };
                    div()
                        .h(layout::CONTROL)
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_2)
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(Icon::new(IconName::ShieldCheck).size(ICON).text_color(color))
                        .child(div().flex_none().child(label))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(title.clone()),
                        )
                        .into_any_element()
                }
                None => {
                    let answer_button = |id: &'static str, label: &'static str, decision: &'static str, primary: bool| {
                        let request_id = request_id.clone();
                        div()
                            .id((id, ix))
                            .h(layout::CONTROL)
                            .px_3()
                            .flex()
                            .items_center()
                            .rounded(layout::RADIUS)
                            .text_size(TEXT)
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .map(|this| {
                                if primary {
                                    this.bg(theme.primary)
                                        .text_color(theme.primary_foreground)
                                        .hover(|this| this.bg(theme.primary_hover))
                                } else {
                                    this.bg(theme.secondary).hover(|this| this.bg(theme.secondary_hover))
                                }
                            })
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.answer(thread_id, request_id.clone(), decision, cx)
                            }))
                    };
                    let duplicate_detail = detail.as_deref().is_some_and(|d| d.trim() == title.trim());
                    let heading = if duplicate_detail {
                        t("Allow running this command?").to_string()
                    } else if title.ends_with('?') {
                        title.clone()
                    } else {
                        tf("Allow {title}?", &[("title", title.clone())])
                    };
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        .gap(layout::SPACE_2)
                        .p(layout::SPACE_3)
                        .rounded_xl()
                        .border_1()
                        .border_color(theme.warning.opacity(0.35))
                        .bg(theme.warning.opacity(0.06))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .flex()
                                .items_start()
                                .gap(layout::SPACE_2)
                                .text_size(TEXT)
                                .font_weight(FontWeight::MEDIUM)
                                .child(
                                    Icon::new(IconName::ShieldQuestionMark)
                                        .size(ICON)
                                        .flex_none()
                                        .mt(px(2.))
                                        .text_color(theme.warning),
                                )
                                .child(div().flex_1().min_w_0().overflow_hidden().child(heading)),
                        )
                        .when_some(detail.clone(), |this, detail| {
                            this.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .px(layout::ROW_INSET)
                                    .py(px(6.))
                                    .rounded(layout::RADIUS)
                                    .bg(theme.secondary)
                                    .font_family(theme.mono_font_family.clone())
                                    .text_size(TEXT)
                                    .line_height(relative(1.5))
                                    .child(detail),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .gap(layout::SPACE_2)
                                .child(answer_button("approve", t("Allow"), "allow", true))
                                .when(options.iter().any(|o| o == "allow_session"), |this| {
                                    this.child(answer_button(
                                        "approve-session",
                                        t("Allow for session"),
                                        "allow_session",
                                        false,
                                    ))
                                })
                                .child(answer_button("deny", t("Deny"), "deny", false)),
                        )
                        .into_any_element()
                }
            },
            ChatItem::Plan(entries) => div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .px(layout::SPACE_4)
                .py(px(10.))
                .rounded_xl()
                .border_1()
                .border_color(theme.border)
                .child(
                    div()
                        .mb_1()
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_2)
                        .text_size(TEXT)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child(Icon::new(IconName::ListTodo).size(ICON))
                        .child(tf(
                            "Plan · {done}/{total}",
                            &[
                                ("done", entries.iter().filter(|e| e.status == "completed").count().to_string()),
                                ("total", entries.len().to_string()),
                            ],
                        )),
                )
                .children(entries.iter().map(|entry| {
                    let done = entry.status == "completed";
                    let active = entry.status == "in_progress";
                    div()
                        .flex()
                        .items_start()
                        .gap(layout::SPACE_2)
                        .text_size(TEXT)
                        .line_height(relative(1.5))
                        .child(
                            Icon::new(if done {
                                IconName::CircleCheck
                            } else if active {
                                IconName::CircleDot
                            } else {
                                IconName::Circle
                            })
                            .size(ICON)
                            .mt(px(3.))
                            .flex_none()
                            .text_color(if done {
                                theme.success
                            } else if active {
                                theme.primary
                            } else {
                                theme.muted_foreground
                            }),
                        )
                        .child(
                            div()
                                .when(done, |this| this.line_through().text_color(theme.muted_foreground))
                                .child(entry.content.clone()),
                        )
                }))
                .into_any_element(),
            ChatItem::Handoff {
                from_agent,
                from_label,
                to_agent,
                to_label,
            } => {
                let line = || div().flex_1().h(px(1.)).bg(theme.border);
                div()
                    .my_2()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(line())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_2)
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(Icon::new(IconName::ArrowLeftRight).size(ICON))
                            .child(t(if from_agent == to_agent { "Model switch" } else { "Context handoff" }))
                            .child(div().w(px(2.)))
                            .child(agent_icon(from_agent, crate::style::size::icon_pixels(cx), cx))
                            .child(div().text_color(theme.foreground).child(from_label.clone()))
                            .child(Icon::new(IconName::ArrowRight).size(ICON))
                            .child(agent_icon(to_agent, crate::style::size::icon_pixels(cx), cx))
                            .child(
                                div()
                                    .text_color(agent_color(to_agent).unwrap_or(theme.foreground))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(to_label.clone()),
                            ),
                    )
                    .child(line())
                    .into_any_element()
            }
            ChatItem::Error(text) => div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(layout::SPACE_2)
                .px_3()
                .py(px(9.))
                .rounded(layout::RADIUS)
                .border_1()
                .border_color(theme.danger.opacity(0.25))
                .bg(theme.danger.opacity(0.08))
                .text_size(TEXT)
                .text_color(theme.danger)
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .gap(layout::SPACE_2)
                        .child(Icon::new(IconName::CircleAlert).size(ICON).mt(px(2.)).flex_none())
                        // Long errors wrap inside the box rather than run past it.
                        .child(div().flex_1().min_w_0().overflow_hidden().child(display_error(text))),
                )
                .when(!is_interrupted_error(text), |this| {
                    this.child(
                        div()
                            .pl(px(24.))
                            .flex()
                            .items_center()
                            .child(
                                Button::new(("err-switch-model", ix))
                                    .outline()
                                    .small()
                                    .text_color(theme.foreground)
                                    .app_icon(IconName::ArrowLeftRight)
                                    .app_label(t("Switch agent and model"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.request_model_picker(window, cx);
                                    })),
                            ),
                    )
                })
                .into_any_element(),
        }
    }

    /// Where the agent runs: this machine or another of the account's. A
    /// thread stays on the machine it started on.
    /// A setting of the composer's context bar that cannot change here.
    fn context_label(
        &self,
        id: &'static str,
        icon: IconName,
        label: impl Into<SharedString>,
        _tooltip: Option<String>,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        div()
            .id(id)
            .h(layout::CONTROL)
            .px_2()
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .text_size(TEXT)
            .text_color(theme.muted_foreground)
            .child(Icon::new(icon).size(ICON))
            .child(label.into())
            .into_any_element()
    }

    /// A setting of the composer's context bar, as a menu button.
    fn context_button(id: &'static str, icon: IconName, label: impl Into<SharedString>, cx: &App) -> Button {
        Button::new(id)
            .ghost()
            .small()
            .h(layout::CONTROL)
            .app_icon(icon)
            .child(div().text_size(TEXT).child(label.into()))
            .text_size(TEXT)
            .text_color(cx.theme().muted_foreground)
            .dropdown_caret(true)
    }

    /// Shown only while the device the agent runs on is offline: the
    /// workspace already says which device it is (another device is another
    /// workspace), so the bar names it just to say why nothing runs.
    fn render_offline_device(&self, thread: Option<&Thread>, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (machine, fallback) = match thread {
            Some(thread) => (thread.machine.as_deref()?, thread.machine_name.as_deref()),
            None => (self.machine.as_deref()?, None),
        };
        if self.machine_online(machine) {
            return None;
        }
        let label = tf("{name} · offline", &[("name", self.machine_name(machine, fallback))]);
        Some(self.context_label("machine", IconName::Monitor, label, None, cx))
    }

    /// The bot picked on the new-conversation screen, while it still belongs to
    /// the shown workspace.
    fn active_picked_bot(&self) -> Option<crate::bots::Bot> {
        if self.active.is_some() || !self.workspace_has_bots() {
            return None;
        }
        let id = self.picked_bot.as_deref()?;
        self.workspace_bots().into_iter().find(|b| b.id == id)
    }

    /// The project or bot a new conversation targets, on the workspace's device.
    fn render_project_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let picked_bot = self.active_picked_bot();
        let current = self.picked_project(None);
        let trigger = if let Some(bot) = &picked_bot {
            Button::new("project-picker")
                .ghost()
                .small()
                .h(layout::CONTROL)
                .child(crate::bots::avatar(&bot.avatar, &bot.id, px(16.), cx))
                .child(div().text_size(TEXT).child(bot.name.clone()))
                .text_size(TEXT)
                .text_color(cx.theme().muted_foreground)
                .dropdown_caret(true)
        } else {
            let label = current.as_ref().map(|p| project_label(p)).unwrap_or_else(|| t("No project").into());
            let icon = if current.is_some() { IconName::Folder } else { IconName::MessageCircle };
            Self::context_button("project-picker", icon, label, cx)
        };
        let picker = self.project_picker.clone();
        Popover::new("project-picker")
            .anchor(Anchor::BottomLeft)
            .open(self.project_picker_open)
            .on_open_change(cx.listener(|this, open: &bool, window, cx| {
                this.project_picker_open = *open;
                if *open {
                    let projects = this.device_projects();
                    let bots_enabled = this.workspace_has_bots();
                    let bots = this.picker_bots();
                    let selected = if let Some(bot) = this.active_picked_bot() {
                        ProjectPickerSelection::Bot(bot.id)
                    } else if let Some(dir) = this.picked_project(None) {
                        ProjectPickerSelection::Project(dir)
                    } else {
                        ProjectPickerSelection::NoProject
                    };
                    this.project_picker
                        .update(cx, |picker, cx| picker.open(projects, bots, bots_enabled, selected, window, cx));
                }
                cx.notify();
            }))
            .p_0()
            .trigger(trigger)
            .content(move |_, _, _| picker.clone())
            .into_any_element()
    }

    pub(crate) fn conversation_project(&self) -> Option<PathBuf> {
        self.picked_project(self.active_thread().as_deref())
    }

    pub(crate) fn draft_project(&self) -> Option<PathBuf> {
        self.picked_project(None)
    }

    /// The project of `thread`, or the one the next new thread works in:
    /// this window's here, the folder last picked on another device.
    fn picked_project(&self, thread: Option<&Thread>) -> Option<PathBuf> {
        match (thread, &self.machine) {
            (Some(thread), _) => thread.project.clone(),
            (None, None) => self.project.clone(),
            (None, Some(machine)) => self.s().store.remote_dirs.get(machine).cloned(),
        }
    }

    fn on_project_picker(
        &mut self,
        _: &Entity<ProjectPicker>,
        event: &ProjectPickerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.project_picker_open = false;
        match event {
            ProjectPickerEvent::New => {
                self.picked_bot = None;
                self.open_project_dialog(None, window, cx);
            }
            ProjectPickerEvent::NewBot => {
                self.picked_bot = None;
                self.open_bot_dialog(None, window, cx);
            }
            ProjectPickerEvent::PickBot(bot_id) => {
                self.picked_bot = Some(bot_id.clone());
                self.focus_composer(window, cx);
            }
            ProjectPickerEvent::Pick(project) => {
                self.picked_bot = None;
                match self.machine.clone() {
                    None => {
                        // Picked for the conversation being written: it stays
                        // that one, in the other project.
                        if *project != self.project {
                            // Switched here first, to a new conversation's tab;
                            // the window then follows, and finds it done.
                            self.project = project.clone();
                            self.tab_set_mut().open_new();
                            self.active = None;
                            self.s().store.save();
                            self.sync_machine(cx);
                            cx.emit(AgentPanelEvent::SwitchProject(project.clone()));
                        }
                    }
                    // A folder on that device: the next thread works in it there.
                    Some(machine) => {
                        match project.clone() {
                            Some(dir) => self.sm().store.remote_dirs.insert(machine, dir),
                            None => self.sm().store.remote_dirs.remove(&machine),
                        };
                        self.s().store.save();
                    }
                }
                self.focus_composer(window, cx);
            }
        }
        cx.notify();
    }

    /// Where the agent edits: the project folder itself, or a git worktree
    /// of it on a branch of the thread's own.
    fn render_workspace_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        // Only a git repository can have worktrees.
        let git = self.project_git.is_some();
        let reuse = self.reuse_worktree.clone().filter(|_| git);
        let worktree = self.use_worktree && git && reuse.is_none();
        let existing = if git { self.project_worktrees() } else { Vec::new() };
        let label: SharedString = match &reuse {
            Some(w) => worktree_label(w).into(),
            None => t(if worktree { "New worktree" } else { "Current folder" }).into(),
        };
        let entity = cx.entity().downgrade();
        Self::context_button("workspace-picker", IconName::FolderGit2, label, cx)
            .dropdown_menu(move |menu, _, _| {
                let local = entity.clone();
                let new = entity.clone();
                let mut menu = menu
                    .item(crate::style::menu_item(t("Current folder")).checked(!worktree && reuse.is_none()).on_click(move |_, _, cx| {
                        local.update(cx, |this, cx| this.set_use_worktree(false, cx)).ok();
                    }))
                    .item(
                        crate::style::menu_item(t(if git { "New worktree" } else { "New worktree (needs git)" }))
                            .checked(worktree)
                            .disabled(!git)
                            .on_click(move |_, _, cx| {
                                new.update(cx, |this, cx| this.set_use_worktree(true, cx)).ok();
                            }),
                    );
                // Or go on in one the project's threads already work in.
                if !existing.is_empty() {
                    menu = menu.separator();
                }
                for w in &existing {
                    let panel = entity.clone();
                    let pick = w.clone();
                    menu = menu.item(
                        crate::style::menu_item(worktree_label(w))
                            .checked(reuse.as_ref().is_some_and(|r| r.same(w)))
                            .on_click(move |_, _, cx| {
                                panel.update(cx, |this, cx| this.set_reuse_worktree(Some(pick.clone()), cx)).ok();
                            }),
                    );
                }
                menu
            })
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.set_composer_menu_open("workspace-picker", *open, cx);
            }))
            .into_any_element()
    }

    /// The worktrees of the repository of the project a new thread goes in,
    /// on the same device, that threads work in (of any project in the
    /// repository): the latest first, each once.
    fn project_worktrees(&self) -> Vec<Worktree> {
        let Some((machine, _)) = self.project_target(None) else { return Vec::new() };
        let Some(repo) = self.project_git.as_ref().map(|g| g.repo.clone()) else { return Vec::new() };
        let s = self.s();
        let mut threads: Vec<&Thread> = s
            .store
            .threads
            .iter()
            .filter(|t| t.machine == machine && t.worktree.as_ref().is_some_and(|w| w.repo == repo))
            .collect();
        threads.sort_by_key(|t| std::cmp::Reverse(t.updated_at));
        let mut found: Vec<Worktree> = Vec::new();
        for worktree in threads.into_iter().filter_map(|t| t.worktree.clone()) {
            if !found.iter().any(|w| w.same(&worktree)) {
                found.push(worktree);
            }
        }
        found
    }

    pub(crate) fn thread_branch(&self, thread: &Thread) -> Option<String> {
        thread.worktree.as_ref().map(|worktree| worktree.branch.clone())
            .or_else(|| thread.start_branch.clone())
            .or_else(|| {
                let target = self.project_target(Some(thread))?;
                if self.git_project.as_ref() != Some(&target) {
                    return None;
                }
                if let Some(branch) = &self.ssh_branch {
                    return Some(Self::ssh_branch_label(branch));
                }
                let git = self.project_git.as_ref()?;
                Some(git.branch.clone().unwrap_or_else(|| t("Detached HEAD").into()))
            })
    }

    fn ssh_branch_label(branch: &str) -> String {
        if branch == "HEAD" { t("Detached HEAD").into() } else { branch.into() }
    }

    fn render_branch_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // A worktree gone on in keeps its branch.
        if let Some(worktree) = self.reuse_worktree.as_ref().filter(|_| self.project_git.is_some()) {
            return Some(self.context_label("branch", IconName::GitBranch, worktree.branch.clone(), Some(t("The worktree's branch").into()), cx));
        }
        if let Some(branch) = &self.ssh_branch {
            return Some(self.context_label("branch", IconName::GitBranch, Self::ssh_branch_label(branch), Some(t("Current branch").into()), cx));
        }
        let git = self.project_git.as_ref()?;
        let picked = self.start_branch.clone();
        let current = git.branch.clone();
        let label = picked.clone().or_else(|| current.clone()).unwrap_or_else(|| t("Detached HEAD").into());
        let branches = git.branches.clone();
        if branches.is_empty() {
            return Some(self.context_label("branch", IconName::GitBranch, label, None, cx));
        }
        let entity = cx.entity().downgrade();
        Some(Self::context_button("branch-picker", IconName::GitBranch, label, cx)
            .dropdown_menu(move |mut menu, _, _| {
                let panel = entity.clone();
                menu = menu.item(crate::style::menu_item(t("Current branch"))
                    .checked(picked.is_none())
                    .on_click(move |_, _, cx| {
                        panel.update(cx, |this, cx| {
                            this.start_branch = None;
                            cx.notify();
                        }).ok();
                    }));
                for branch in &branches {
                    let panel = entity.clone();
                    let branch = branch.clone();
                    menu = menu.item(crate::style::menu_item(branch.clone())
                        .checked(picked.as_ref() == Some(&branch))
                        .on_click(move |_, _, cx| {
                            panel.update(cx, |this, cx| {
                                this.start_branch = Some(branch.clone());
                                cx.notify();
                            }).ok();
                        }));
                }
                menu
            })
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.set_composer_menu_open("branch-picker", *open, cx);
            }))
            .into_any_element())
    }

    fn set_use_worktree(&mut self, on: bool, cx: &mut Context<Self>) {
        self.use_worktree = on;
        self.reuse_worktree = None;
        cx.notify();
    }

    fn set_reuse_worktree(&mut self, worktree: Option<Worktree>, cx: &mut Context<Self>) {
        self.reuse_worktree = worktree;
        cx.notify();
    }

    /// A bot chat's working folder or the active thread's worktree, shown
    /// in place of the project.
    pub fn work_dir(&self) -> Option<PathBuf> {
        let thread = self.active_thread().filter(|t| t.machine.is_none())?;
        if thread.is_bot_chat() && self.active_bot().is_some_and(|b| b.is_cloud()) {
            return None;
        }
        if thread.is_bot_chat() || thread.is_group_chat() {
            let dir = thread.chat_workspace()?;
            let custom = thread.group.as_ref().and_then(|g| g.folder.as_ref()).is_some();
            if !custom {
                let _ = std::fs::create_dir_all(&dir);
            }
            return (custom || dir.exists()).then_some(dir);
        }
        let dir = thread.worktree.as_ref()?.dir_for(thread.project.as_deref()?);
        dir.exists().then_some(dir)
    }

    /// The other device the conversation shown runs on (the open thread's,
    /// or a new thread's) and its folder there; `None` on this device. The
    /// workspace points its surfaces there.
    pub fn remote_location(&self) -> Option<(String, Option<PathBuf>)> {
        match self.active_thread() {
            Some(thread) => {
                let machine = thread.machine.clone()?;
                let folder = match &thread.worktree {
                    Some(worktree) => worktree
                        .checkout_dir
                        .clone()
                        .or_else(|| thread.project.as_deref().map(|project| worktree.dir_for(project)))
                        .or_else(|| (!worktree.path.as_os_str().is_empty()).then(|| worktree.path.clone()))
                        .or_else(|| thread.project.clone()),
                    None => thread
                        .project
                        .clone()
                        .or_else(|| thread.group.as_ref().and_then(|g| g.folder.clone()))
                        .or_else(|| {
                            thread
                                .bot
                                .as_deref()
                                .and_then(|id| self.s().store.bot(id).and_then(|b| b.folder.clone()))
                        }),
                };
                Some((machine, folder))
            }
            None => {
                let machine = self.machine.clone()?;
                let dir = self.s().store.remote_dirs.get(&machine).cloned();
                Some((machine, dir))
            }
        }
    }

    fn render_composer(&self, thread: Option<&Thread>, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        // A group chat runs no agent of its own: its bots work, each in its
        // own thread, and anything written goes to all of them.
        let group = thread.filter(|t| t.group.is_some());
        let picked_bot = thread.is_none().then(|| self.active_picked_bot()).flatten();
        let is_bot_composer = thread.is_some_and(|t| t.is_bot_chat() || t.is_group_chat());
        let show_agent_controls = !is_bot_composer && picked_bot.is_none();
        let show_model_picker = show_agent_controls;
        let group_busy = group.is_some_and(|t| !self.hub.read(cx).group_busy(t.id).is_empty());
        let running = group_busy || thread.is_some_and(|t| self.s().running.contains(&t.id));
        let composer = self.composer.read(cx).value();
        let is_artifacts = self.is_artifacts_command(&composer);
        let has_text = !composer.trim().is_empty() || !self.attachments.is_empty();
        let (agent, model, effort) = self.composer_selection(thread);
        let needs_choice = thread.is_some_and(|t| needs_private_agent_choice(t, agent.as_deref()));
        let can_send = is_artifacts
            || has_text
                && !needs_choice
                && (agent.is_some() || picked_bot.is_some() || thread.is_some_and(Thread::is_group_chat));
        let will_queue = !is_artifacts && group.is_none()
            && thread.is_some_and(|t| self.is_busy(t.id) || self.s().pending_prompts.contains_key(&t.id));
        let entity = cx.entity().downgrade();

        // Agent and model, for the open thread or the next new one.
        let has_remote_runners = self.runner_devices().len() > 1;
        let agent_picker = match (&self.agents, agent) {
            _ if !show_model_picker => div().into_any_element(),
            // No local agent available/enabled yet, but other connected devices
            // exist: let the user open the picker to pick a remote runner agent!
            (None | Some(Ok(_)), None) if has_remote_runners => {
                let picker = self.picker.clone();
                Popover::new("model-picker")
                    .anchor(Anchor::BottomLeft)
                    .open(self.picker_open && !running)
                    .on_open_change(cx.listener(|this, open: &bool, window, cx| {
                        this.set_picker_open(*open, window, cx)
                    }))
                    .p_0()
                    .trigger(
                        Button::new("agent-picker-remote")
                            .ghost()
                            .small()
                            .h(layout::CONTROL)
                            .disabled(running)
                            .text_color(theme.muted_foreground)
                            .app_icon(IconName::Server)
                            .app_label(t("Choose remote agent")),
                    )
                    .content(move |_, _, _| picker.clone())
                    .into_any_element()
            }
            (None, None) => div()
                .px_2()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(t("Detecting agents…"))
                .into_any_element(),
            // Short where the agent goes; the reason, and a retry, on click.
            (Some(Err(err)), _) => {
                let error: SharedString = display_error(err).into();
                let retry = entity.clone();
                Popover::new("agents-error")
                    .anchor(Anchor::BottomLeft)
                    .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                        this.set_composer_menu_open("agents-error", *open, cx);
                    }))
                    .trigger(
                        Button::new("agents-error-button")
                            .ghost()
                            .small()
                            .h(layout::CONTROL)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(layout::SPACE_2)
                                    .text_size(TEXT)
                                    .text_color(theme.danger)
                                    .child(Icon::new(IconName::CircleAlert).size(ICON))
                                    .child(t("Agents unavailable")),
                            ),
                    )
                    .content(move |_, _, cx| {
                        let retry = retry.clone();
                        div()
                            .w(px(360.))
                            .p(layout::SPACE_3)
                            .flex()
                            .flex_col()
                            .gap(layout::SPACE_2)
                            .child(
                                div()
                                    .text_size(TEXT)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t("Agents unavailable")),
                            )
                            .child(
                                div()
                                    .text_size(TEXT)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(error.clone()),
                            )
                            .child(
                                div().flex().justify_end().child(
                                    Button::new("agents-retry")
                                        .small()
                                        .app_label(t("Try again"))
                                        .on_click(move |_, _, cx| {
                                            retry.update(cx, |panel, cx| panel.retry_agents(cx)).ok();
                                        }),
                                ),
                            )
                    })
                    .into_any_element()
            }
            // Installed but every one turned off: Settings → Agents turns
            // them on (the choice holds for every device).
            (Some(Ok(agents)), None) if agents.iter().any(|a| a.available) => Button::new("enable-agents")
                .ghost()
                .small()
                .text_color(theme.muted_foreground)
                .app_icon(IconName::Bot)
                .app_label(t("Enable an agent first"))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.emit(AgentPanelEvent::OpenAgentSettings(this.agents_machine.clone()));
                }))
                .into_any_element(),
            // Settings → Agents installs or configures agents on the active device.
            (Some(Ok(_)), None) => Button::new("install-agents")
                .ghost()
                .small()
                .text_color(theme.muted_foreground)
                .app_icon(IconName::Bot)
                .app_label(if self.agents_machine.is_none() {
                    t("Install a local agent first")
                } else {
                    t("No agent installed")
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.emit(AgentPanelEvent::OpenAgentSettings(this.agents_machine.clone()));
                }))
                .into_any_element(),
            (None | Some(Ok(_)), Some(agent)) => {
                // A new bot runs the provider's default. Only name that model
                // when the provider actually identified it as the default.
                let unknown_default = model.is_none() && thread.is_some_and(Thread::is_bot_chat)
                    && !self.picker.read(cx).models(&agent).is_some_and(|models| models.iter().any(|m| m.default));
                let label = if let Some(t) = thread.filter(|_| needs_choice) {
                    format!("{} · {}", self.model_label(&t.agent, t.model.as_deref(), cx), crate::i18n::t("Not installed"))
                } else if unknown_default {
                    self.agent_display_name(&agent)
                } else {
                    self.model_label(&agent, model.as_deref(), cx)
                };
                let icon = thread.filter(|_| needs_choice).map_or(agent.as_str(), |t| t.agent.as_str());
                // The effort rides along, where the model offers a choice.
                let effort_label = (!needs_choice && !unknown_default && !self.model_efforts(&agent, model.as_deref(), cx).is_empty())
                    .then(|| crate::model_picker::effort_label(effort.as_deref()));
                let picker = self.picker.clone();
                Popover::new("model-picker")
                    .anchor(Anchor::BottomLeft)
                    .open(self.picker_open && !running)
                    .on_open_change(cx.listener(|this, open: &bool, window, cx| {
                        this.set_picker_open(*open, window, cx)
                    }))
                    .p_0()
                    .trigger(
                        Button::new("agent-picker")
                            .ghost()
                            .small().h(layout::CONTROL)
                            .disabled(running)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(layout::SPACE_2)
                                    .text_size(TEXT)
                                    .child(agent_icon(icon, crate::style::size::icon_pixels(cx), cx))
                                    .child(label)
                                    .when_some(effort_label, |this, effort| {
                                        this.child(div().text_color(theme.muted_foreground).child(effort))
                                    })
                                    .child(
                                        Icon::new(IconName::ChevronDown)
                                            .size(ICON)
                                            .text_color(theme.muted_foreground),
                                    ),
                            ),
                    )
                    .content(move |_, _, _| picker.clone())
                    .into_any_element()
            }
        };

        // The context bar under the box: where a new conversation runs, and
        // how. A conversation's own is settled, and the project overview in
        // the title bar shows it, so it only says when its device is offline.
        let offline_device = self.render_offline_device(thread, cx);
        let choosing = thread.is_none();
        let project_picker = choosing.then(|| self.render_project_picker(cx));
        let has_project = choosing && picked_bot.is_none() && self.project_target(None).is_some();
        let workspace_picker = has_project.then(|| self.render_workspace_picker(cx));
        let branch = has_project.then(|| self.render_branch_picker(cx)).flatten();
        let bar_empty = offline_device.is_none() && project_picker.is_none();

        let access = thread.map_or(&self.access, |t| &t.access).clone();
        let access_picker = Button::new("access-picker")
            .ghost()
            .small().h(layout::CONTROL)
            .app_icon(match access.as_str() {
                    "edit" => IconName::FilePen,
                    "ask" => IconName::ShieldQuestionMark,
                    "read_only" => IconName::Lock,
                    _ => IconName::LockOpen,
            })
            .child(div().text_size(TEXT).child(access_name(&access)))
            .text_size(TEXT)
            .text_color(theme.muted_foreground)
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                for (id, name) in ACCESS_LEVELS {
                    let entity = entity.clone();
                    menu = menu.item(crate::style::menu_item(t(name)).checked(access == id).on_click(
                        move |_, _, cx| {
                            entity.update(cx, |this, cx| this.set_access(id, cx)).ok();
                        },
                    ));
                }
                menu
            })
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.set_composer_menu_open("access-picker", *open, cx);
            }));

        let action_size = if is_bot_composer { px(32.) } else { layout::CONTROL };
        let action = div()
            .id("composer-action")
            .size(action_size)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .map(|this| {
                if can_send {
                    this.bg(theme.primary)
                        .cursor_pointer()
                        .hover(|this| this.bg(theme.primary_hover))
                        .child(
                            Icon::new(if will_queue { IconName::ListEnd } else { IconName::ArrowUp })
                                .size(ICON)
                                .text_color(theme.primary_foreground),
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.send(window, cx)))
                } else if running {
                    this.bg(theme.foreground)
                        .cursor_pointer()
                        .child(div().size(px(10.)).rounded(px(2.)).bg(theme.background))
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                } else {
                    this.bg(theme.secondary)
                        .child(Icon::new(IconName::ArrowUp).size(ICON).text_color(theme.muted_foreground))
                }
            });

        // Back at a large Claude thread after its prompt cache expired: offer a
        // lightweight Compact toggle chip right beside Send (like T3 Code) so
        // the next message compacts first unless the user opts to keep full history.
        let compact_chip = thread
            .filter(|_| !is_bot_composer)
            .and_then(|t| Some((t.id, self.resume_compaction_tokens(t, running)?)))
            .map(|(id, tokens)| {
                let keep = self.keep_full_history.contains(&id);
                let tok = format_tokens(tokens);
                let label = if keep {
                    tf("Keep {tokens}", &[("tokens", tok.clone())])
                } else {
                    tf("Compact {tokens}", &[("tokens", tok.clone())])
                };
                let tip = if keep {
                    tf(
                        "Next send keeps all {tokens} tokens. Click to compact first.",
                        &[("tokens", tok)],
                    )
                } else {
                    tf(
                        "Cache expired: next send compacts {tokens} tokens first. Click to keep full history.",
                        &[("tokens", tok)],
                    )
                };
                Button::new("composer-compact-toggle")
                    .ghost()
                    .small()
                    .h(layout::CONTROL)
                    .when(!keep, |this| this.bg(theme.accent.opacity(0.6)))
                    .text_color(if keep { theme.muted_foreground } else { theme.foreground })
                    .app_icon(IconName::Minimize)
                    .child(div().text_size(TEXT).child(label))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.keep_full_history.remove(&id) {
                            this.keep_full_history.insert(id);
                        }
                        cx.notify();
                    }))
                    .app_tooltip(tip)
            });

        let attachments_view = (!self.attachments.is_empty()).then(|| self.render_composer_attachments(&theme, cx));
        let input_box = if is_bot_composer {
            self.render_bot_composer_box(self.bot_composer_expanded, attachments_view, action, will_queue && can_send, &theme, cx)
        } else {
            self.with_composer_file_drop(
                div()
                    .id("composer")
                    .w_full()
                    .min_w_0()
                    .rounded(layout::BUBBLE_RADIUS)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_sm()
                    .p(layout::SPACE_3)
                    .flex()
                    .flex_col()
                    .gap(layout::SPACE_2),
                cx,
            )
            .children(attachments_view)
                .child(
                    div()
                        .text_size(TEXT)
                        // The textarea pads its text on every side and offers no
                        // way to turn that off; step out by as much, so the text
                        // sits the box's own padding from its edges, like the
                        // attachments and buttons do. On the left it stays in
                        // line with the "+" glyph below, which its button and
                        // icon inset by about 4px; the top keeps the same gap
                        // to the box's edge as the left (the line's own leading
                        // already makes up most of it).
                        .ml(-gpui_kit::component::Size::default().input_px() + px(4.))
                        .mr(-gpui_kit::component::Size::default().input_px())
                        .mt(-gpui_kit::component::Size::default().input_py() + px(2.))
                        .child({
                            let panel = cx.entity().downgrade();
                            Textarea::new(&self.composer).text_size(TEXT)
                                .appearance(false)
                                .bordered(false)
                                .on_paste(move |item, _, cx| {
                                    panel.update(cx, |this, cx| this.paste(item, cx)).unwrap_or(false)
                                })
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_1)
                        // Icon buttons have room around their glyphs; pull them
                        // left by that, so the glyph lines up with the text.
                        // (Not down: the round send button on the right is drawn
                        // to its edge and already keeps the box's padding.)
                        .ml(px(-5.))
                        // One "+" in every composer; what it adds is in its menu.
                        // Files for an agent on another machine are copied there
                        // when the message is sent.
                        .child({
                            let panel = cx.entity().downgrade();
                            crate::style::chrome_button("composer-add")
                                .app_icon(IconName::Plus)
                                .text_color(theme.muted_foreground)
                                .dropdown_menu(move |menu, _, _| {
                                    let panel = panel.clone();
                                    menu.item(
                                        crate::style::menu_item_with_icon(t("Upload attachment"), IconName::Paperclip)
                                            .on_click(move |_, window, cx| {
                                                panel.update(cx, |this, cx| this.attach_images(window, cx)).ok();
                                            }),
                                    )
                                })
                                .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                                    this.set_composer_menu_open("composer-add", *open, cx);
                                }))
                        })
                        .when(show_agent_controls, |this| this.child(access_picker))
                        .child(div().flex_1())
                        .when(will_queue && can_send, |this| {
                            this.child(
                                div()
                                    .mr_2()
                                    .text_size(TEXT)
                                    .text_color(theme.muted_foreground)
                                    .child(t("Enter to queue")),
                            )
                        })
                        .when(show_model_picker, |this| {
                            this.child(agent_picker).child(div().w(layout::SPACE_1))
                        })
                        .when_some(compact_chip, |this, chip| {
                            this.child(chip).child(div().w(layout::SPACE_1))
                        })
                        .child(action),
                )
                .into_any_element()
        };

        let divider = || div().w(px(1.)).h(px(14.)).mx_1().bg(theme.border);
        let context_bar = div()
            .px(layout::SPACE_2)
            .pt(layout::SPACE_2)
            .flex()
            .items_center()
            .flex_wrap()
            .gap(layout::SPACE_1)
            // The divider only parts the project from an offline device's notice.
            .when_some(offline_device, |this, notice| {
                this.child(notice).when(project_picker.is_some(), |this| this.child(divider()))
            })
            .children(project_picker)
            .when_some(workspace_picker, |this, picker| {
                this.child(
                    div()
                        .ml_auto()
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_1)
                        .child(picker)
                        .when_some(branch, |this, branch| this.child(branch)),
                )
            });

        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .when_some(thread.and_then(|t| self.render_background_tasks(t.id, cx)), |this, tasks| this.child(tasks))
            .when_some(thread.and_then(|t| self.render_pending_prompts(t.id, cx)), |this, queue| this.child(queue))
            .child(self.with_mention_menu(thread, input_box, window, cx))
            .when(!bar_empty, |this| this.child(context_bar))
            .into_any_element()
    }

    /// Match the shared textarea's minimum row count and placeholder to whether
    /// it is serving a bot conversation (single-line pill) or a normal chat.
    fn sync_composer_for_mode(
        &mut self,
        placeholder_name: Option<String>,
        is_bot_composer: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.composer_single_line != is_bot_composer {
            self.composer_single_line = is_bot_composer;
            if !is_bot_composer {
                self.bot_composer_expanded = false;
            }
            let min_rows = if is_bot_composer { 1 } else { 2 };
            self.composer.update(cx, |composer, cx| composer.set_auto_grow(min_rows, 12, cx));
        }
        let placeholder: SharedString = if is_bot_composer {
            match placeholder_name {
                Some(name) => tf("Message {name}", &[("name", name)]).into(),
                None => t("Ask anything, or describe a change to make").into(),
            }
        } else {
            t("Ask anything, or describe a change to make").into()
        };
        if self.composer.read(cx).presentation().placeholder().as_ref() != placeholder.as_ref() {
            self.composer.update(cx, |composer, cx| composer.set_placeholder(placeholder, window, cx));
        }
    }

    fn compute_bot_composer_expanded(&self, text: &str, cx: &App) -> bool {
        let state = self.composer.read(cx);
        let wrap_rows = state.display_map().wrap_row_count();
        let fits_single_line = if text.is_empty() {
            true
        } else if let (Some(bounds), Some(line_height)) =
            (state.range_to_bounds(&(0..text.len())), state.line_height())
        {
            // Expanded mode removes the two 32px side buttons (~72px wider);
            // add hysteresis margin so soft-wrapped text never oscillates.
            let single_width = (state.input_bounds().size.width - px(104.)).max(px(80.));
            bounds.size.height <= line_height * 1.5 && bounds.size.width < single_width
        } else {
            false
        };
        next_bot_composer_expanded(
            self.bot_composer_expanded,
            text,
            !self.attachments.is_empty(),
            wrap_rows,
            fits_single_line,
        )
    }

    /// Track whether the bot composer should show as a single-line pill or an
    /// expanded multi-line card.
    fn update_bot_composer_expanded(&mut self, text: &str, cx: &App) -> bool {
        self.bot_composer_expanded = self.compute_bot_composer_expanded(text, cx);
        self.bot_composer_expanded
    }

    fn render_composer_attachments(
        &self,
        theme: &gpui_kit::component::Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let panel = cx.entity().downgrade();
        div()
            .flex()
            .flex_wrap()
            .gap(layout::SPACE_2)
            .children(self.attachments.iter().enumerate().map(|(ix, path)| {
                let open_path = path.clone();
                let source_machine = self.remote_attachments.get(path).cloned();
                let click_machine = source_machine.clone();
                let click_panel = panel.clone();
                let remove = cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.remove_attachment(ix, cx)
                });
                let image_display = if is_image_path(path) {
                    match &source_machine {
                        Some(device) if !path.is_file() => self.resolve_remote_image_preview(device, path, cx),
                        _ => Some(path.clone()),
                    }
                } else {
                    None
                };
                // A non-image file (or remote image still loading): compact chip with ×.
                let Some(display_path) = image_display else {
                    return div()
                        .id(("attachment", ix))
                        .h(px(32.))
                        .max_w(px(240.))
                        .pl(layout::SPACE_2)
                        .pr(px(4.))
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .rounded(layout::RADIUS)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .cursor_pointer()
                        .hover(|this| this.bg(theme.secondary_hover))
                        .child(file_label(path, theme))
                        .child(
                            div()
                                .id(("remove-attachment", ix))
                                .flex_none()
                                .size(px(20.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(4.))
                                .text_color(theme.muted_foreground)
                                .hover(|this| this.bg(theme.foreground.opacity(0.08)).text_color(theme.foreground))
                                .child(Icon::new(IconName::X).size(px(12.)))
                                .on_click(remove),
                        )
                        .on_click(move |_, _, cx| {
                            let _ = click_panel.update(cx, |_, cx| {
                                cx.emit(AgentPanelEvent::OpenFile {
                                    machine: click_machine.clone(),
                                    path: open_path.clone(),
                                });
                            });
                        })
                        .into_any_element();
                };
                div()
                    .id(("attachment", ix))
                    .group("attachment")
                    .relative()
                    .size(px(64.))
                    .rounded(layout::RADIUS)
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .child(img(display_path).size_full().object_fit(ObjectFit::Cover))
                    .on_click(move |_, _, cx| {
                        let _ = click_panel.update(cx, |_, cx| {
                            cx.emit(AgentPanelEvent::OpenFile {
                                machine: click_machine.clone(),
                                path: open_path.clone(),
                            });
                        });
                    })
                    .child(
                        div()
                            .id(("remove-attachment", ix))
                            .absolute()
                            .top(px(3.))
                            .right(px(3.))
                            .size(rems(1.5))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(theme.foreground.opacity(0.7))
                            .invisible()
                            .group_hover("attachment", |this| this.visible())
                            .child(
                                Icon::new(IconName::X)
                                    .size(ICON)
                                    .text_color(theme.background),
                            )
                            .on_click(remove),
                    )
                    .into_any_element()
            }))
            .into_any_element()
    }

    /// Accept dropped files — from the file tree (local or remote) or from the OS — into the composer.
    fn with_composer_file_drop(&self, composer: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        composer
            .can_drop(|drag, _, _| can_drop_composer_attachment(drag))
            .drag_over::<DraggedFile>(|style, _, _, cx| style.border_color(cx.theme().primary))
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.border_color(cx.theme().primary))
            .on_drop(cx.listener(|this, file: &DraggedFile, window, cx| {
                this.attach_dragged_file(file.machine.clone(), file.path.clone(), cx);
                this.focus_composer(window, cx);
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                let files = droppable_attachment_paths(paths.paths());
                if !files.is_empty() {
                    this.attach_files(files, cx);
                    this.focus_composer(window, cx);
                }
            }))
    }

    /// Bot chat composer: starts as a single-line pill with concentric circular
    /// "+" and send buttons, and expands into a rounded multi-line card as text
    /// grows or files are attached.
    fn render_bot_composer_box(
        &self,
        expanded: bool,
        attachments: Option<AnyElement>,
        action: impl IntoElement,
        show_queue_hint: bool,
        theme: &gpui_kit::component::Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        const BUTTON: Pixels = px(32.);
        const INSET: Pixels = px(6.);
        const RADIUS: Pixels = px(22.); // BUTTON / 2 + INSET, concentric in both modes

        let panel = cx.entity().downgrade();
        let add_bg = theme.secondary;
        let add_fg = theme.foreground.opacity(0.75);
        let add_button = Button::new("composer-add")
            .custom(
                gpui_kit::component::button::ButtonCustomVariant::new(cx)
                    .color(add_bg)
                    .hover(theme.secondary_hover)
                    .active(theme.secondary_active)
                    .foreground(add_fg)
                    .shadow(false),
            )
            .flex_none()
            .size(BUTTON)
            .w(BUTTON)
            .h(BUTTON)
            .p_0()
            .rounded(BUTTON / 2.)
            .rounded_full()
            .bg(add_bg)
            .border_1()
            .border_color(theme.border)
            .text_color(add_fg)
            .app_icon(IconName::Plus)
            .dropdown_menu(move |menu, _, _| {
                let panel = panel.clone();
                menu.item(
                    crate::style::menu_item_with_icon(t("Upload attachment"), IconName::Paperclip)
                        .on_click(move |_, window, cx| {
                            panel.update(cx, |this, cx| this.attach_images(window, cx)).ok();
                        }),
                )
            })
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.set_composer_menu_open("composer-add", *open, cx);
            }));

        let panel = cx.entity().downgrade();
        let textarea = Textarea::new(&self.composer)
            .small()
            .text_size(TEXT)
            .appearance(false)
            .bordered(false)
            .on_paste(move |item, _, cx| {
                panel.update(cx, |this, cx| this.paste(item, cx)).unwrap_or(false)
            });

        let shell = self.with_composer_file_drop(
            div()
                .id("composer")
                .w_full()
                .min_w_0()
                .rounded(RADIUS)
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .shadow_sm(),
            cx,
        );

        if !expanded {
            return shell
                .p(INSET)
                .flex()
                .items_center()
                .gap(px(2.))
                .child(add_button)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .min_h(BUTTON)
                        .flex()
                        .items_center()
                        .cursor_text()
                        .text_size(TEXT)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                if !this.composer_focus_handle(cx).is_focused(window) {
                                    this.focus_composer(window, cx);
                                }
                            }),
                        )
                        .child(textarea),
                )
                .when(show_queue_hint, |this| {
                    this.child(
                        div()
                            .mr(layout::SPACE_1)
                            .flex_none()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(t("Enter to queue")),
                    )
                })
                .child(action)
                .into_any_element();
        }

        let has_attachments = attachments.is_some();
        shell
            .flex()
            .flex_col()
            .when_some(attachments, |this, attachments| {
                this.child(div().px(px(14.)).pt(px(12.)).pb(px(4.)).child(attachments))
            })
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(6.))
                    .pt(if has_attachments { px(4.) } else { px(10.) })
                    .pb(px(2.))
                    .text_size(TEXT)
                    .child(textarea),
            )
            .child(
                div()
                    .px(INSET)
                    .pb(INSET)
                    .pt(px(6.))
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .child(add_button)
                    .child(div().flex_1())
                    .when(show_queue_hint, |this| {
                        this.child(
                            div()
                                .text_size(TEXT)
                                .text_color(theme.muted_foreground)
                                .child(t("Enter to queue")),
                        )
                    })
                    .child(action),
            )
            .into_any_element()
    }

    /// While the open thread has a background task running, redraw once a
    /// second: its time moves on.
    fn ensure_tasks_tick(&mut self, cx: &mut Context<Self>) {
        let running = self.active.is_some_and(|id| self.s().has_running_task(id));
        if !running || self.tasks_tick.is_some() {
            return;
        }
        self.tasks_tick = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
            let go_on = this
                .update(cx, |this, cx| {
                    let go_on = this.active.is_some_and(|id| this.s().has_running_task(id));
                    if go_on {
                        cx.notify();
                    } else {
                        this.tasks_tick = None;
                    }
                    go_on
                })
                .unwrap_or(false);
            if !go_on {
                break;
            }
        }));
    }

    /// What the thread's agent runs in the background, above the composer:
    /// a line saying how many run (or that they ended), which opens to one
    /// row per task. Ended ones stay until the next message.
    fn render_background_tasks(&self, id: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        let tasks: Vec<agl::protocol::BackgroundTask> = self.s().shown_tasks(id).into_iter().cloned().collect();
        if tasks.is_empty() {
            return None;
        }
        let running = tasks.iter().filter(|t| t.running()).count();
        let theme = cx.theme().clone();
        let now = agl::protocol::now_ms();
        let failed = tasks.iter().any(|t| t.status == "failed");
        let summary = if running > 0 {
            tf("{n} background tasks running", &[("n", running.to_string())])
        } else if failed {
            t("A background task failed").to_string()
        } else {
            t("Background tasks finished").to_string()
        };
        let expanded = self.tasks_expanded;
        let status_icon = |task: &agl::protocol::BackgroundTask| -> AnyElement {
            match task.status.as_str() {
                "running" => Spinner::new().with_size(px(12.)).color(theme.primary).into_any_element(),
                "completed" => Icon::new(IconName::CircleCheck).size(ICON).text_color(theme.success).into_any_element(),
                "failed" => Icon::new(IconName::CircleAlert).size(ICON).text_color(theme.danger).into_any_element(),
                _ => Icon::new(IconName::X).size(ICON).text_color(theme.muted_foreground).into_any_element(),
            }
        };
        let header = div()
            .id("background-tasks-header")
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .px(layout::SPACE_3)
            .py(layout::SPACE_1)
            .cursor_pointer()
            .text_size(TEXT)
            .child(if running > 0 {
                Spinner::new().with_size(px(12.)).color(theme.primary).into_any_element()
            } else if failed {
                Icon::new(IconName::CircleAlert).size(ICON).text_color(theme.danger).into_any_element()
            } else {
                Icon::new(IconName::CircleCheck).size(ICON).text_color(theme.success).into_any_element()
            })
            .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(summary))
            .child(
                Icon::new(if expanded { IconName::ChevronDown } else { IconName::ChevronRight })
                    .size(ICON)
                    .text_color(theme.muted_foreground),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.tasks_expanded = !this.tasks_expanded;
                cx.notify();
            }));
        let rows = tasks.iter().enumerate().map(|(ix, task)| {
            let kind = match task.kind.as_str() {
                "bash" => t("Command").to_string(),
                "agent" => t("Subagent").to_string(),
                other => other.to_string(),
            };
            let status = match task.status.as_str() {
                "running" => format_span(now.saturating_sub(task.started_at)),
                "completed" => t("Done").to_string(),
                "failed" => t("Failed").to_string(),
                _ => t("Stopped").to_string(),
            };
            let description = if task.description.is_empty() { task.id.clone() } else { task.description.clone() };
            div()
                .id(("background-task", ix))
                .flex()
                .flex_col()
                .px(layout::SPACE_3)
                .py(layout::SPACE_1)
                .border_t_1()
                .border_color(theme.border)
                .text_size(TEXT)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_2)
                        .child(div().flex_none().w(px(14.)).flex().justify_center().child(status_icon(task)))
                        .child(div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(description))
                        .child(div().flex_none().text_color(theme.muted_foreground).child(kind))
                        .child(div().flex_none().min_w(px(48.)).text_right().text_color(theme.muted_foreground).child(status)),
                )
                .when_some(task.summary.clone().filter(|_| !task.running()), |this, summary| {
                    this.child(
                        div()
                            .pl(px(22.))
                            .text_color(theme.muted_foreground)
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(summary),
                    )
                })
        });
        Some(
            div()
                .id("background-tasks")
                .w_full()
                .max_h(px(200.))
                .overflow_x_hidden()
                .overflow_y_scroll()
                .mb(layout::SPACE_2)
                .rounded(layout::RADIUS)
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .child(header)
                .when(expanded, |this| this.children(rows))
                .into_any_element(),
        )
    }

    /// Render a sent (in-flight or failed) prompt right in the transcript as a
    /// user message bubble, with a loading spinner (or retry indicator) on its
    /// left so it transitions smoothly into the committed `ChatItem::User`.
    fn render_pending_user_message(
        &self,
        thread_id: u64,
        pending_ix: usize,
        prompt: &PendingPrompt,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use std::hash::{Hash as _, Hasher as _};
        let theme = cx.theme().clone();
        let message = &prompt.message;
        let turn_id = prompt.turn_id.clone();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (thread_id, &turn_id).hash(&mut h);
        let turn_hash = h.finish();

        let has_text = !message.text.is_empty();
        let has_images = !message.images.is_empty();
        let failed_error = match &prompt.state {
            PromptState::Failed(err) => Some(err.clone()),
            _ => None,
        };

        let left_status: AnyElement = match &failed_error {
            Some(error) => Button::new(("retry-pending-left", turn_hash))
                .ghost()
                .small()
                .text_color(theme.danger)
                .app_icon(IconName::CircleAlert)
                .accessibility_label("Retry queued message")
                .on_click(cx.listener({
                    let turn_id = turn_id.clone();
                    move |this, _, _, cx| this.retry_pending_prompt(thread_id, &turn_id, cx)
                }))
                .app_tooltip(tf("Retry send · {error}", &[("error", error.clone())]))
                .into_any_element(),
            None => div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    Spinner::new()
                        .with_size(crate::style::size::icon_pixels(cx))
                        .color(theme.muted_foreground),
                )
                .into_any_element(),
        };

        let attachments = has_images.then(|| {
            let (machine, _) = self.thread_location(thread_id);
            let resolved = self.resolve_attachment_items(&message.images, machine.as_deref(), cx);
            render_attachment_items(
                "pending-user-image",
                pending_ix,
                &resolved,
                true,
                (360., 260.),
                machine,
                cx.entity().downgrade(),
                &theme,
            )
        });

        let text_bubble = has_text.then(|| {
            div()
                .max_w(relative(0.82))
                .px(layout::SPACE_4)
                .py(layout::SPACE_3)
                .rounded(layout::BUBBLE_RADIUS)
                .bg(theme.secondary)
                .text_size(TEXT)
                .line_height(relative(1.6))
                .child(gpui_kit::base::SelectableText::new(
                    ("pending-user-message", turn_hash),
                    message.text.clone(),
                ))
        });

        let mut left_status = Some(left_status);
        let mut root = div()
            .group("user-message")
            .flex()
            .flex_col()
            .items_end()
            .gap(layout::SPACE_2)
            .when_some(
                {
                    let time = message.at.filter(|&at| at > 0).map(clock_time).filter(|s| !s.is_empty());
                    if message.fresh {
                        Some(match time {
                            Some(time) => format!("{} · {time}", t("New session")),
                            None => t("New session").to_string(),
                        })
                    } else if message.task.is_some() {
                        time
                    } else {
                        None
                    }
                },
                |this, label| {
                    this.child(
                        div()
                            .w_full()
                            .mb(layout::SPACE_2)
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_3)
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(div().flex_1().h(px(1.)).bg(theme.border))
                            .child(label)
                            .child(div().flex_1().h(px(1.)).bg(theme.border)),
                    )
                },
            )
            .when_some(message.task.clone(), |this, task| {
                let title = self.s().store.tasks.iter().find(|t| t.id == task).map(|t| t.title.clone());
                this.child(
                    div()
                        .id(("pending-user-task", turn_hash))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .cursor_pointer()
                        .hover(|this| this.text_color(theme.foreground))
                        .child(Icon::new(IconName::CalendarClock).size(ICON))
                        .child(match title {
                            Some(title) => tf("Scheduled task · {title}", &[("title", title)]),
                            None => t("Scheduled task (deleted)").to_string(),
                        })
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(AgentPanelEvent::OpenTask(task.clone())))),
                )
            });

        if let Some(attachments) = attachments {
            if has_text {
                root = root.child(attachments);
            } else {
                root = root.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(layout::SPACE_2)
                        .children(left_status.take())
                        .child(attachments),
                );
            }
        }
        if let Some(bubble) = text_bubble {
            root = root.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(layout::SPACE_2)
                    .children(left_status.take())
                    .child(bubble),
            );
        }

        if let Some(error) = failed_error {
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_1)
                    .text_size(TEXT)
                    .child(div().text_color(theme.danger).child(t("Send failed")))
                    .child(
                        Button::new(("retry-pending-prompt", turn_hash))
                            .ghost()
                            .small()
                            .text_color(theme.muted_foreground)
                            .app_icon(IconName::RefreshCw)
                            .accessibility_label("Retry queued message")
                            .on_click(cx.listener({
                                let turn_id = turn_id.clone();
                                move |this, _, _, cx| this.retry_pending_prompt(thread_id, &turn_id, cx)
                            }))
                            .app_tooltip(tf("Retry send · {error}", &[("error", error)])),
                    )
                    .child(
                        Button::new(("remove-pending-prompt", turn_hash))
                            .ghost()
                            .small()
                            .text_color(theme.muted_foreground)
                            .app_icon(IconName::X)
                            .accessibility_label("Remove queued message")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_pending_prompt(thread_id, &turn_id, cx)
                            }))
                            .app_tooltip(t("Remove queued message")),
                    ),
            );
        } else if has_text || has_images {
            let copied_key = (thread_id, usize::MAX - pending_ix);
            let copied = self.copied == Some(copied_key);
            let text = message.text.clone();
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_1)
                    .invisible()
                    .when(has_text, |this| {
                        this.group_hover("user-message", |this| this.visible()).child(
                            Button::new(("copy-pending-user-message", turn_hash))
                                .ghost()
                                .small()
                                .text_color(theme.muted_foreground)
                                .app_icon(if copied { IconName::Check } else { IconName::Copy })
                                .accessibility_label(t("Copy"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                                    this.copied = Some(copied_key);
                                    cx.notify();
                                }))
                                .app_tooltip(t("Copy")),
                        )
                    })
                    .when(!has_text, |this| {
                        // Reserve the same hover-bar height as `ChatItem::User`
                        // so committing the prompt causes no vertical shift.
                        this.child(
                            Button::new(("pending-spacer", turn_hash))
                                .ghost()
                                .small()
                                .app_icon(IconName::Copy),
                        )
                    }),
            );
        }

        root.into_any_element()
    }

    fn render_pending_prompts(&self, id: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        let shared = self.s();
        let prompts = shared.pending_prompts.get(&id)?;
        let queued: Vec<(usize, &PendingPrompt)> = prompts
            .iter()
            .enumerate()
            .filter(|(_, prompt)| !show_pending_in_transcript(&prompt.state))
            .collect();
        if queued.is_empty() {
            return None;
        }
        let theme = cx.theme().clone();
        let can_steer = self.can_steer(id);
        Some(
            div()
                .id("pending-prompts")
                .w_full()
                .max_h(px(160.))
                .overflow_x_hidden()
                .overflow_y_scroll()
                .mb(layout::SPACE_2)
                .rounded(layout::RADIUS)
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .children(queued.into_iter().enumerate().map(|(row_ix, (queue_ix, prompt))| {
                    let turn_id = prompt.turn_id.clone();
                    let text = prompt.message.text.lines().next().unwrap_or("");
                    let status = match &prompt.state {
                        PromptState::Waiting | PromptState::Accepted { queued: true } => t("Queued"),
                        PromptState::Sending | PromptState::Accepted { queued: false } => t("Sending…"),
                        PromptState::Failed(_) => t("Send failed"),
                    };
                    let row = div()
                        .id(SharedString::from(turn_id.clone()))
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_2)
                        .px(layout::SPACE_3)
                        .py(layout::SPACE_1)
                        .when(row_ix > 0, |row| row.border_t_1().border_color(theme.border))
                        .text_size(TEXT)
                        .children(prompt.message.images.iter().take(3).map(|path| {
                            if is_image_path(path) {
                                img(path.clone())
                                    .size(px(24.))
                                    .flex_none()
                                    .rounded(layout::RADIUS)
                                    .object_fit(ObjectFit::Cover)
                                    .into_any_element()
                            } else {
                                Icon::new(IconName::FileText).size(ICON).flex_none()
                                    .text_color(theme.muted_foreground).into_any_element()
                            }
                        }))
                        .when(prompt.message.images.len() > 3, |row| {
                            row.child(div().flex_none().child(format!("+{}", prompt.message.images.len() - 3)))
                        })
                        .child(
                            div().flex_1().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap()
                                .child(if text.is_empty() { t("Image attachment").into() } else { text.to_owned() }),
                        )
                        .child(div().flex_none().text_color(theme.muted_foreground).child(status));
                    let row = match &prompt.state {
                        PromptState::Failed(error) => row.child(
                            crate::style::chrome_button("retry-prompt")
                                .app_icon(IconName::RefreshCw)
                                .accessibility_label("Retry queued message")
                                .on_click(cx.listener({
                                    let turn_id = turn_id.clone();
                                    move |this, _, _, cx| this.retry_pending_prompt(id, &turn_id, cx)
                                }))
                                .app_tooltip(tf("Retry send · {error}", &[("error", error.to_string())])),
                        ),
                        PromptState::Waiting if queue_ix == 0 && can_steer => row.child(
                            Button::new("steer-prompt")
                                .ghost()
                                .small()
                                .h(layout::CONTROL)
                                .app_label(t("Steer"))
                                .on_click(cx.listener({
                                    let turn_id = turn_id.clone();
                                    move |this, _, _, cx| {
                                        if this.sm().pending_prompt_mut(id, &turn_id).is_some() {
                                            this.dispatch_prompt(id, true, cx);
                                        }
                                    }
                                }))
                                .app_tooltip(t("Send into the current turn")),
                        ),
                        _ => row,
                    };
                    row.when(!prompt.is_submitted(), |row| {
                        row.child(
                            crate::style::chrome_button("remove-prompt")
                                .app_icon(IconName::X)
                                .accessibility_label("Remove queued message")
                                .on_click(cx.listener(move |this, _, _, cx| this.remove_pending_prompt(id, &turn_id, cx)))
                                .app_tooltip(t("Remove queued message")),
                        )
                    })
                }))
                .into_any_element(),
        )
    }
}

/// Whether a pending prompt renders directly in the transcript as a user
/// message bubble (with a loading spinner or failed indicator on the left)
/// rather than in the queued-messages bar above the composer.
fn show_pending_in_transcript(state: &PromptState) -> bool {
    matches!(
        state,
        PromptState::Sending
            | PromptState::Accepted { queued: false }
            | PromptState::Failed(_)
    )
}

/// How the transcript lays out: single items, or runs of tool calls.
#[derive(Debug, PartialEq)]
enum Block {
    Single(usize),
    Group(Vec<usize>),
    /// Images the agent generated one after another, shown side by side.
    Gallery(Vec<usize>),
}

/// Approved permission requests and turn markers leave no visible trace.
fn is_hidden(item: &ChatItem) -> bool {
    matches!(item, ChatItem::Approval { decision: Some(d), .. } if d != "deny")
        || matches!(item, ChatItem::TurnEnd { .. })
}

fn is_step(item: &ChatItem) -> bool {
    matches!(item, ChatItem::Tool { .. } | ChatItem::Thinking(_)) || is_hidden(item)
}

fn is_tool_run(item: &ChatItem) -> bool {
    matches!(item, ChatItem::Tool { .. }) || is_hidden(item)
}

/// Fold runs of two or more tool calls (with settled approvals in between)
/// into groups; thinking stays outside groups so each reasoning phase remains
/// visible as a milestone during long turns. Hidden items outside a group are
/// dropped.
fn group_items(items: &[ChatItem], ixs: &[usize]) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut run: Vec<usize> = Vec::new();
    let flush = |run: &mut Vec<usize>, blocks: &mut Vec<Block>| {
        let tools = run
            .iter()
            .filter(|&&ix| matches!(items[ix], ChatItem::Tool { .. }))
            .count();
        if tools >= 2 {
            blocks.push(Block::Group(std::mem::take(run)));
        } else {
            blocks.extend(
                run.drain(..)
                    .filter(|&ix| !is_hidden(&items[ix]))
                    .map(Block::Single),
            );
        }
    };
    for &ix in ixs {
        if is_generated_image(&items[ix]) {
            flush(&mut run, &mut blocks);
            match blocks.last_mut() {
                Some(Block::Gallery(gallery)) => gallery.push(ix),
                _ => blocks.push(Block::Gallery(vec![ix])),
            }
        } else if is_tool_run(&items[ix]) {
            run.push(ix);
        } else {
            flush(&mut run, &mut blocks);
            blocks.push(Block::Single(ix));
        }
    }
    flush(&mut run, &mut blocks);
    blocks
}

/// One finished turn: the work before the agent's final message, folded
/// under "Worked for …", and what stays in view.
#[derive(Clone)]
struct Turn {
    /// The user's message, if the turn has one.
    user: Option<usize>,
    work: Vec<usize>,
    /// Final message, errors, plans, pending approvals, handoffs.
    visible: Vec<usize>,
    ms: Option<u64>,
    end: Option<usize>,
}

impl Turn {
    fn from_body(items: &[ChatItem], user: Option<usize>, body: &[usize]) -> Self {
        let end = body.iter().find_map(|&ix| match items[ix] {
            ChatItem::TurnEnd { ms, .. } => Some((ix, ms)),
            _ => None,
        });
        // The final message is the last thing the agent said after its last tool.
        let last_tool = body.iter().rposition(|&ix| matches!(items[ix], ChatItem::Tool { .. }));
        let final_message = body
            .iter()
            .rposition(|&ix| matches!(items[ix], ChatItem::Assistant(_)))
            .filter(|&pos| last_tool.is_none_or(|tool| pos > tool));
        let (mut work, mut visible) = (Vec::new(), Vec::new());
        for (pos, &ix) in body.iter().enumerate() {
            let stays = Some(pos) == final_message
                || matches!(
                    items[ix],
                    ChatItem::Error(_) | ChatItem::Plan(_) | ChatItem::Handoff { .. } | ChatItem::Question { .. }
                )
                || matches!(items[ix], ChatItem::Approval { decision: None, .. })
                || is_generated_image(&items[ix]);
            if stays { visible.push(ix) } else { work.push(ix) }
        }
        Self {
            user,
            work,
            visible,
            ms: end.and_then(|(_, ms)| ms),
            end: end.map(|(ix, _)| ix),
        }
    }

    fn member_work(items: &[ChatItem], range: std::ops::Range<usize>) -> Option<Self> {
        // A member's user message contains its private prompt. Its published
        // answer and error are already represented by the chat message.
        let indices: Vec<_> = (range.start..range.end.min(items.len()))
            .filter(|&ix| !matches!(items[ix], ChatItem::User(_) | ChatItem::Assistant(_) | ChatItem::Error(_)))
            .collect();
        indices.iter().any(|&ix| !is_hidden(&items[ix])).then(|| Self::from_body(items, None, &indices))
    }

    fn copyable_answer(&self, items: &[ChatItem]) -> Option<(usize, String)> {
        self.visible.iter().rev().find_map(|&ix| {
            let ChatItem::Assistant(text) = &items[ix] else { return None };
            let text = without_control_lines(text);
            (!text.trim().is_empty()).then(|| (ix, text.into_owned()))
        })
    }
}

/// An image the agent made: the answer itself, so it stays in view.
fn is_generated_image(item: &ChatItem) -> bool {
    !generated_images(item).is_empty()
}

/// The images a "Generate image" call made. One saved before oversized
/// images fell back to their file has none, but its output names the file.
fn generated_images(item: &ChatItem) -> Vec<PathBuf> {
    let ChatItem::Tool { title, images, output, .. } = item else {
        return Vec::new();
    };
    if title != "Generate image" {
        return Vec::new();
    }
    if !images.is_empty() {
        return images.clone();
    }
    let saved = PathBuf::from(output.as_deref().unwrap_or_default().trim());
    if saved.is_absolute() && is_image_path(&saved) && saved.is_file() {
        vec![saved]
    } else {
        Vec::new()
    }
}

/// A while in a few words: 45 s, 12 min, 1 h 12 min.
fn idle_text(secs: u64) -> String {
    match secs {
        0..60 => tf("{s}s idle", &[("s", secs.to_string())]),
        60..3600 => tf("{m}m idle", &[("m", (secs / 60).to_string())]),
        _ => tf("{h}h {m}m idle", &[("h", (secs / 3600).to_string()), ("m", (secs % 3600 / 60).to_string())]),
    }
}

/// What a missed cache cost, in a sentence.
fn cache_miss_text(sent: u64, why: CacheMiss) -> String {
    let tokens = format_tokens(sent);
    match why {
        CacheMiss::Expired { idle } => tf(
            "The cache had expired when this turn started ({idle} after the last one): {tokens} tokens were sent again in full.",
            &[("idle", idle_text(idle)), ("tokens", tokens)],
        ),
        CacheMiss::Switched => tf(
            "The agent or model changed, so the cache was not used: {tokens} tokens were sent again in full.",
            &[("tokens", tokens)],
        ),
        CacheMiss::Missed { idle: Some(idle) } => tf(
            "This turn missed the cache ({idle} after the last one): {tokens} tokens were sent again in full.",
            &[("idle", idle_text(idle)), ("tokens", tokens)],
        ),
        CacheMiss::Missed { idle: None } => tf(
            "This turn missed the cache: {tokens} tokens were sent again in full.",
            &[("tokens", tokens)],
        ),
    }
}

/// Read an image's header dimensions with an in-memory cache so repeated GPUI
/// renders do not hit the filesystem.
fn cached_image_dimensions(path: &std::path::Path) -> Option<(u32, u32)> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (u32, u32)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(dims) = guard.get(path)
    {
        return Some(*dims);
    }
    let dims = image::image_dimensions(path).ok().filter(|&(w, h)| w > 0 && h > 0)?;
    if let Ok(mut guard) = cache.lock() {
        if guard.len() > 512 {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), dims);
    }
    Some(dims)
}

fn fit_image_dimensions(dims: (u32, u32), max_w: f32, max_h: f32) -> (f32, f32) {
    let (w, h) = (dims.0 as f32, dims.1 as f32);
    let scale = (max_w / w).min(max_h / h).min(1.0);
    ((w * scale).round().max(24.), (h * scale).round().max(24.))
}

/// Wire Markdown links so:
/// - local or remote file links open in the right-hand Preview surface;
/// - local directories reveal in Finder / File Explorer;
/// - web links from a remote device (or localhost) open in the right-hand
///   Browser surface backed by that device;
/// - other local web URLs open in the system browser.
pub(super) fn bind_markdown_links(
    md: gpui_kit::component::text::TextView,
    panel: WeakEntity<AgentPanel>,
    machine: Option<String>,
    workspace: Option<PathBuf>,
) -> gpui_kit::component::text::TextView {
    let remote = machine.is_some();
    md.on_link_click(move |url, _, _, cx| {
        if let Some(resolved) = crate::style::resolve_file_link(url, workspace.as_deref(), remote) {
            let _ = panel.update(cx, |_, cx| {
                cx.emit(AgentPanelEvent::OpenFile {
                    machine: machine.clone(),
                    path: resolved.path.clone(),
                });
            });
        } else if !remote && let Some(path) = crate::style::local_path(url, workspace.as_deref()) {
            cx.reveal_path(&path);
        } else if is_web_url(url) && (remote || is_loopback_url(url)) {
            let _ = panel.update(cx, |_, cx| {
                cx.emit(AgentPanelEvent::OpenUrl {
                    machine: machine.clone(),
                    url: url.to_string(),
                });
            });
        } else {
            cx.open_url(url);
        }
    })
}

fn is_web_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn is_loopback_url(url: &str) -> bool {
    crate::browser_host::is_loopback_url(url)
}

pub(super) fn contains_file_path(list: &[PathBuf], candidate: &std::path::Path, remote: bool) -> bool {
    if list.iter().any(|existing| {
        if remote {
            crate::paths::same_remote_path(existing, candidate)
        } else {
            existing == candidate
        }
    }) {
        return true;
    }
    if !remote
        && let Ok(canon) = candidate.canonicalize()
    {
        return list.iter().any(|existing| existing.canonicalize().is_ok_and(|c| c == canon));
    }
    false
}

pub(super) fn push_unique_file(list: &mut Vec<PathBuf>, candidate: PathBuf, remote: bool) {
    if !contains_file_path(list, &candidate, remote) {
        list.push(candidate);
    }
}

/// Evidence for whether a local file or image linked in a reply was actually
/// generated by the current turn (rather than an existing workspace file merely
/// read or mentioned).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TurnGenerationScope {
    /// Whether this turn executed a completed tool capable of creating or
    /// writing files (e.g. a non-read-only shell `Run` or custom generator).
    pub has_mutating_tool: bool,
    /// Inclusive Unix-second timestamp window `[start, end]` for files written
    /// during this turn.
    pub window: Option<(u64, u64)>,
}

impl TurnGenerationScope {
    pub(super) fn from_slice(
        slice: &[ChatItem],
        end_at: Option<u64>,
        duration_ms: Option<u64>,
        live: bool,
    ) -> Self {
        let has_mutating_tool = slice.iter().any(is_mutating_tool_item);
        let window = turn_time_window(end_at, duration_ms, live);
        Self {
            has_mutating_tool,
            window,
        }
    }

    fn from_turn(
        items: &[ChatItem],
        work_ixs: &[usize],
        end_at: Option<u64>,
        duration_ms: Option<u64>,
        live: bool,
    ) -> Self {
        let has_mutating_tool = work_ixs
            .iter()
            .filter_map(|&ix| items.get(ix))
            .any(is_mutating_tool_item);
        let window = turn_time_window(end_at, duration_ms, live);
        Self {
            has_mutating_tool,
            window,
        }
    }

    pub(super) fn matches_mtime(&self, secs: u64) -> bool {
        let Some((start, end)) = self.window else {
            return false;
        };
        self.has_mutating_tool && secs >= start && secs <= end
    }

    /// True only when this turn ran a mutating tool AND `path` is an existing
    /// local file whose modification time falls inside this turn's time window.
    pub(super) fn produced_local_file(&self, path: &std::path::Path) -> bool {
        if !self.has_mutating_tool || self.window.is_none() {
            return false;
        }
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        let Ok(modified) = meta.modified() else {
            return false;
        };
        let Ok(secs) = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
        else {
            return false;
        };
        self.matches_mtime(secs)
    }
}

fn turn_time_window(end_at: Option<u64>, duration_ms: Option<u64>, live: bool) -> Option<(u64, u64)> {
    if let Some(end_secs) = end_at {
        // Round duration up to whole seconds + 1s for filesystem timestamp granularity.
        let dur_secs = duration_ms.map(|ms| ms.div_ceil(1000)).unwrap_or(60);
        let start = end_secs.saturating_sub(dur_secs.saturating_add(1));
        let end = end_secs.saturating_add(2);
        return Some((start, end));
    }
    if live {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
        return Some((now.saturating_sub(300), now.saturating_add(5)));
    }
    None
}

fn is_readonly_shell_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return true;
    }
    // Redirections, subshells writing files, or `tee` can create files.
    if trimmed.contains('>') || trimmed.contains("| tee") || trimmed.contains("|tee") {
        return false;
    }
    let first = trimmed.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    matches!(
        first.as_str(),
        "ls" | "ll"
            | "la"
            | "dir"
            | "cat"
            | "type"
            | "get-content"
            | "get-childitem"
            | "select-string"
            | "head"
            | "tail"
            | "less"
            | "more"
            | "wc"
            | "stat"
            | "file"
            | "pwd"
            | "find"
            | "fd"
            | "rg"
            | "grep"
            | "egrep"
            | "fgrep"
            | "tree"
            | "du"
            | "df"
            | "which"
            | "where"
            | "whoami"
            | "open"
            | "xdg-open"
            | "explorer"
            | "explorer.exe"
            | "start"
    )
}

fn is_mutating_tool_item(item: &ChatItem) -> bool {
    let ChatItem::Tool {
        title,
        detail,
        status,
        ..
    } = item
    else {
        return false;
    };
    if *status != ToolStatus::Done {
        return false;
    }
    let (canonical_title, canonical_detail) = canonical_tool(title, detail.as_deref());
    match canonical_title {
        "Read" | "Search" | "View image" | "Web" | "Update todos" => false,
        "Run" => !canonical_detail.is_some_and(is_readonly_shell_command),
        _ => true,
    }
}

/// Images explicitly produced by a completed tool (excluding read/view/observation tools).
pub(super) fn generated_tool_images(item: &ChatItem) -> Vec<PathBuf> {
    let ChatItem::Tool {
        title,
        detail,
        images,
        status,
        ..
    } = item
    else {
        return Vec::new();
    };
    if *status != ToolStatus::Done {
        return Vec::new();
    }
    let (canonical_title, _) = canonical_tool(title, detail.as_deref());
    if canonical_title == "Generate image" {
        return generated_images(item);
    }
    if matches!(
        canonical_title,
        "Read" | "View image" | "Search" | "Web" | "Computer" | "Browser" | "Update todos"
    ) {
        return Vec::new();
    }
    images.clone()
}

/// Whether `path` lives inside a thread's own downloaded-files directory
/// (`<codeany_home>/threads/<thread_id>/files/<name>`), such as files
/// materialized from a FastClaw cloud agent turn.
pub(super) fn is_thread_produced_file(path: &std::path::Path, remote: bool) -> bool {
    let Some(files_dir) = crate::paths::remote_parent(path) else {
        return false;
    };
    if crate::paths::remote_file_name(&files_dir).as_deref() != Some("files") {
        return false;
    }
    let Some(thread_dir) = crate::paths::remote_parent(&files_dir) else {
        return false;
    };
    let Some(thread_id) = crate::paths::remote_file_name(&thread_dir) else {
        return false;
    };
    if thread_id.is_empty() || !thread_id.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let Some(threads_dir) = crate::paths::remote_parent(&thread_dir) else {
        return false;
    };
    if crate::paths::remote_file_name(&threads_dir).as_deref() != Some("threads") {
        return false;
    }
    if !remote {
        let expected_root = crate::paths::home().join("threads");
        if threads_dir == expected_root {
            return true;
        }
        if let (Ok(a), Ok(b)) = (threads_dir.canonicalize(), expected_root.canonicalize())
            && a == b
        {
            return true;
        }
    }
    crate::paths::remote_parent(&threads_dir)
        .and_then(|p| crate::paths::remote_file_name(&p))
        .is_some_and(|name| matches!(name.as_str(), ".codeany" | ".codeany-dev"))
}

/// Extract local images and files linked in Markdown ONLY when `scope` confirms
/// they were created/modified during this turn (or materialized in a thread's
/// own downloaded-files directory).
fn extract_generated_links(
    text: &str,
    workspace: Option<&std::path::Path>,
    scope: TurnGenerationScope,
    images_out: &mut Vec<PathBuf>,
    files_out: &mut Vec<PathBuf>,
) {
    use markdown::{ParseOptions, mdast::Node, to_mdast};

    fn walk(
        node: &Node,
        workspace: Option<&std::path::Path>,
        scope: TurnGenerationScope,
        images_out: &mut Vec<PathBuf>,
        files_out: &mut Vec<PathBuf>,
    ) {
        match node {
            Node::Image(image) => {
                if let Some(resolved) = crate::style::resolve_file_link(&image.url, workspace, false)
                    && is_image_path(&resolved.path)
                    && (scope.produced_local_file(&resolved.path) || is_thread_produced_file(&resolved.path, false))
                    && cached_image_dimensions(&resolved.path).is_some()
                {
                    push_unique_file(images_out, resolved.path, false);
                }
            }
            Node::Link(link) => {
                if let Some(resolved) = crate::style::resolve_file_link(&link.url, workspace, false)
                    && !resolved.has_line_anchor
                    && (scope.produced_local_file(&resolved.path) || is_thread_produced_file(&resolved.path, false))
                {
                    if is_image_path(&resolved.path) {
                        if cached_image_dimensions(&resolved.path).is_some() {
                            push_unique_file(images_out, resolved.path, false);
                        }
                    } else if is_deliverable_extension(&resolved.path) {
                        push_unique_file(files_out, resolved.path, false);
                    }
                }
            }
            _ => {}
        }
        if let Some(children) = node.children() {
            for child in children {
                walk(child, workspace, scope, images_out, files_out);
            }
        }
    }

    if !text.contains('[') {
        return;
    }
    let Ok(root) = to_mdast(text, &ParseOptions::gfm()) else {
        return;
    };
    walk(&root, workspace, scope, images_out, files_out);
}

/// Extract non-line-anchored file link candidates from Markdown text on a
/// remote device so they can be batch-probed for mtime against `TurnGenerationScope`.
fn extract_remote_link_candidates(
    text: &str,
    workspace: Option<&std::path::Path>,
    out: &mut Vec<PathBuf>,
) {
    use markdown::{ParseOptions, mdast::Node, to_mdast};

    fn walk(node: &Node, workspace: Option<&std::path::Path>, out: &mut Vec<PathBuf>) {
        match node {
            Node::Image(image) => {
                if let Some(resolved) = crate::style::resolve_file_link(&image.url, workspace, true) {
                    push_unique_file(out, resolved.path, true);
                }
            }
            Node::Link(link) => {
                if let Some(resolved) = crate::style::resolve_file_link(&link.url, workspace, true)
                    && !resolved.has_line_anchor
                    && (is_image_path(&resolved.path) || is_deliverable_extension(&resolved.path))
                {
                    push_unique_file(out, resolved.path, true);
                }
            }
            _ => {}
        }
        if let Some(children) = node.children() {
            for child in children {
                walk(child, workspace, out);
            }
        }
    }

    if !text.contains('[') {
        return;
    }
    let Ok(root) = to_mdast(text, &ParseOptions::gfm()) else {
        return;
    };
    walk(&root, workspace, out);
}

/// Probe modification times (Unix seconds) for a batch of remote paths in one
/// round-trip. Supports macOS, Linux, and Windows remote hosts.
fn probe_remote_mtimes(machine: &str, paths: &[PathBuf]) -> Vec<Option<u64>> {
    if paths.is_empty() {
        return Vec::new();
    }
    let is_windows = crate::paths::is_windows_path(&paths[0]);
    let cwd = crate::paths::remote_parent(&paths[0])
        .unwrap_or_else(|| PathBuf::from(if is_windows { r"C:\" } else { "/" }));
    let path_strs: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();

    let run_powershell = || {
        let ps_script = "$args | ForEach-Object { if (Test-Path -LiteralPath $_ -PathType Leaf) { [DateTimeOffset]::new((Get-Item -LiteralPath $_).LastWriteTimeUtc).ToUnixTimeSeconds() } else { '' } }";
        let mut win_argv: Vec<&str> = vec!["powershell", "-NoProfile", "-Command", ps_script];
        win_argv.extend(path_strs.iter().map(String::as_str));
        crate::exec::run(Some(machine), &cwd, &win_argv, &[])
            .ok()
            .filter(|out| out.ok())
            .map(|out| parse_mtime_lines(&out.stdout, paths.len()))
    };

    if is_windows {
        if let Some(mtimes) = run_powershell() {
            return mtimes;
        }
    }

    // POSIX (macOS + Linux): pass paths as positional args so spaces/quotes need no escaping.
    let mut posix_argv: Vec<&str> = vec![
        "sh",
        "-c",
        "for p in \"$@\"; do if [ -f \"$p\" ]; then stat -f %m -- \"$p\" 2>/dev/null || stat -c %Y -- \"$p\" 2>/dev/null || echo \"\"; else echo \"\"; fi; done",
        "_",
    ];
    posix_argv.extend(path_strs.iter().map(String::as_str));
    if let Ok(out) = crate::exec::run(Some(machine), &cwd, &posix_argv, &[])
        && out.ok()
    {
        return parse_mtime_lines(&out.stdout, paths.len());
    }

    if !is_windows
        && let Some(mtimes) = run_powershell()
    {
        return mtimes;
    }

    vec![None; paths.len()]
}

fn parse_mtime_lines(stdout: &str, expected: usize) -> Vec<Option<u64>> {
    let mut results = Vec::with_capacity(expected);
    for line in stdout.lines().take(expected) {
        results.push(line.trim().parse::<u64>().ok());
    }
    results.resize(expected, None);
    results
}

pub(super) fn is_deliverable_extension(path: &std::path::Path) -> bool {
    let ext = crate::paths::remote_extension(path)
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "md" | "markdown"
            | "mdx"
            | "html"
            | "htm"
            | "svg"
            | "pdf"
            | "csv"
            | "tsv"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "key"
            | "pages"
            | "numbers"
            | "epub"
            | "txt"
            | "rtf"
    )
}

/// Extract a written/edited deliverable file path from a completed `ChatItem::Tool` item.
pub(super) fn collect_written_file_from_item(
    item: &ChatItem,
    workspace: Option<&std::path::Path>,
    remote: bool,
    out: &mut Vec<PathBuf>,
) {
    let ChatItem::Tool {
        title,
        detail,
        path,
        status,
        ..
    } = item
    else {
        return;
    };
    if *status != ToolStatus::Done {
        return;
    }
    let (canonical_title, canonical_detail) = canonical_tool(title, detail.as_deref());
    if !matches!(canonical_title, "Edit" | "Write") {
        return;
    }
    let raw = path
        .clone()
        .or_else(|| canonical_detail.map(PathBuf::from));
    let Some(mut resolved) = raw else {
        return;
    };
    if !crate::paths::is_any_absolute(&resolved) {
        let Some(base) = workspace else {
            return;
        };
        resolved = crate::paths::remote_join(base, &resolved.to_string_lossy());
    }
    if is_image_path(&resolved) || !is_deliverable_extension(&resolved) {
        return;
    }
    if !remote && !resolved.is_file() {
        return;
    }
    push_unique_file(out, resolved, remote);
}

/// Find the deepest common parent directory of `paths`. Falls back to
/// `workspace` or the first file's parent when paths only share the filesystem root.
fn common_parent_dir(paths: &[PathBuf], workspace: Option<&std::path::Path>) -> PathBuf {
    if paths.first().is_some_and(|p| crate::paths::is_windows_path(p)) {
        let parents: Vec<String> = paths
            .iter()
            .map(|p| {
                crate::paths::remote_parent(p)
                    .unwrap_or_else(|| p.clone())
                    .to_string_lossy()
                    .replace('/', "\\")
            })
            .collect();
        let Some(first) = parents.first() else {
            return workspace.map(PathBuf::from).unwrap_or_default();
        };
        fn split_segs(s: &str) -> Vec<&str> {
            s.trim_end_matches('\\')
                .split('\\')
                .filter(|seg| !seg.is_empty())
                .collect()
        }
        let mut common = split_segs(first);
        for parent in &parents[1..] {
            let segs = split_segs(parent);
            let matched = common
                .iter()
                .zip(segs.iter())
                .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
                .count();
            common.truncate(matched);
            if common.is_empty() {
                break;
            }
        }
        // Only a drive root (e.g. `["D:"]`) or empty: prefer workspace or first parent.
        if common.len() <= 1 {
            return workspace
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(first));
        }
        let joined = if first.starts_with(r"\\") {
            format!(r"\\{}", common.join(r"\"))
        } else {
            common.join(r"\")
        };
        return PathBuf::from(joined);
    }

    let mut parents = paths
        .iter()
        .map(|p| p.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(p.as_path()));
    let Some(first) = parents.next() else {
        return workspace.map(PathBuf::from).unwrap_or_default();
    };
    let mut common: Vec<std::path::Component<'_>> = first.components().collect();
    for parent in parents {
        let matched = common
            .iter()
            .zip(parent.components())
            .take_while(|(a, b)| *a == b)
            .count();
        common.truncate(matched);
        if common.is_empty() {
            break;
        }
    }
    let dir: PathBuf = common.into_iter().collect();
    if dir.as_os_str().is_empty() || dir.parent().is_none() {
        return workspace
            .map(PathBuf::from)
            .unwrap_or_else(|| first.to_path_buf());
    }
    dir
}

fn directory_card_subtitle(
    dir: &std::path::Path,
    workspace: Option<&std::path::Path>,
    is_local: bool,
) -> String {
    if let Some(root) = workspace
        && let Some(rel) = crate::paths::remote_strip_prefix(dir, root)
    {
        if rel.is_empty() {
            return crate::paths::remote_file_name(root)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| root.display().to_string());
        }
        return rel;
    }
    if is_local
        && let Some(home) = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
        && let Ok(rel) = dir.strip_prefix(&home)
    {
        if rel.as_os_str().is_empty() {
            return "~".to_string();
        }
        return format!("~/{}", rel.display());
    }
    dir.display().to_string()
}

/// Render clickable file cards under a message.
///
/// - 1–2 deliverable files: show individual file cards (clicking opens the file
///   in the right-hand Preview surface; local cards also offer Reveal in Finder).
/// - 3+ deliverable files: collapse into a single summary card (`xxx 等 N 个文件`)
///   whose click opens their common directory in the right-hand Files panel.
pub(super) fn render_file_cards(
    id_prefix: &'static str,
    ix: usize,
    paths: &[PathBuf],
    machine: Option<String>,
    workspace: Option<&std::path::Path>,
    panel: WeakEntity<AgentPanel>,
    theme: &gpui_kit::component::Theme,
) -> AnyElement {
    const COLLAPSE_AT: usize = 3;
    let is_local = machine.is_none();
    if paths.len() >= COLLAPSE_AT {
        let first_name = crate::paths::remote_file_name(&paths[0])
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| paths[0].display().to_string());
        let title = tf(
            "{name} ({count} files)",
            &[("name", first_name), ("count", paths.len().to_string())],
        );
        let target_dir = common_parent_dir(paths, workspace);
        let subtitle = directory_card_subtitle(&target_dir, workspace, is_local);
        let open_dir = target_dir.clone();
        let card_machine = machine;
        let card_panel = panel;

        return div()
            .w_full()
            .flex()
            .flex_wrap()
            .gap(layout::SPACE_2)
            .child(
                div()
                    .id((id_prefix, ix * 64))
                    .min_w(px(210.))
                    .max_w(px(360.))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(12.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .cursor_pointer()
                    .hover(|this| this.bg(theme.list_hover).border_color(theme.foreground.opacity(0.2)))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .on_click(move |_, _, cx| {
                        let _ = card_panel.update(cx, |_, cx| {
                            cx.emit(AgentPanelEvent::OpenDirectory {
                                machine: card_machine.clone(),
                                path: open_dir.clone(),
                            });
                        });
                    })
                    .child(
                        div()
                            .size(px(32.))
                            .flex_none()
                            .rounded(px(8.))
                            .bg(theme.secondary)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Icon::new(IconName::FolderOpen)
                                    .size(ICON)
                                    .text_color(theme.foreground.opacity(0.8)),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(TEXT)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(title),
                            )
                            .when(!subtitle.is_empty(), |this| {
                                this.child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(11.))
                                        .text_color(theme.muted_foreground)
                                        .child(subtitle),
                                )
                            }),
                    )
                    .child(
                        Icon::new(IconName::ChevronRight)
                            .size(ICON)
                            .flex_none()
                            .text_color(theme.muted_foreground.opacity(0.7)),
                    ),
            )
            .into_any_element();
    }

    let reveal_tooltip = crate::surfaces::preview::reveal_label();
    div()
        .w_full()
        .flex()
        .flex_wrap()
        .gap(layout::SPACE_2)
        .children(paths.iter().enumerate().map(|(n, path)| {
            let open_path = path.clone();
            let reveal_path = path.clone();
            let card_machine = machine.clone();
            let card_panel = panel.clone();
            let kind = crate::surfaces::preview::FileKind::from_path(path);
            let name = crate::paths::remote_file_name(path)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| path.display().to_string());
            let ext = crate::paths::remote_extension(path)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_uppercase());
            let size = is_local
                .then(|| std::fs::metadata(path).ok().map(|m| crate::surfaces::preview::format_bytes(m.len())))
                .flatten();
            let rel_dir = workspace
                .and_then(|root| crate::paths::remote_strip_prefix(path, root))
                .and_then(|rel| crate::paths::remote_parent(std::path::Path::new(&rel)))
                .map(|p| p.display().to_string())
                .filter(|s| !s.is_empty());
            let mut meta_parts = Vec::new();
            if let Some(ext) = ext {
                meta_parts.push(ext);
            }
            if let Some(size) = size {
                meta_parts.push(size);
            } else if let Some(dir) = rel_dir {
                meta_parts.push(dir);
            }
            let subtitle = meta_parts.join(" · ");
            let card_group = SharedString::from(format!("{id_prefix}-g-{ix}-{n}"));

            div()
                .id((id_prefix, ix * 64 + n))
                .group(card_group.clone())
                .min_w(px(210.))
                .max_w(px(320.))
                .px(px(10.))
                .py(px(8.))
                .rounded(px(12.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .cursor_pointer()
                .hover(|this| this.bg(theme.list_hover).border_color(theme.foreground.opacity(0.2)))
                .flex()
                .items_center()
                .gap(px(10.))
                .on_click(move |_, _, cx| {
                    let _ = card_panel.update(cx, |_, cx| {
                        cx.emit(AgentPanelEvent::OpenFile {
                            machine: card_machine.clone(),
                            path: open_path.clone(),
                        });
                    });
                })
                .child(
                    div()
                        .size(px(32.))
                        .flex_none()
                        .rounded(px(8.))
                        .bg(theme.secondary)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(Icon::new(kind.icon()).size(ICON).text_color(theme.foreground.opacity(0.8))),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(TEXT)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(name),
                        )
                        .when(!subtitle.is_empty(), |this| {
                            this.child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(11.))
                                    .text_color(theme.muted_foreground)
                                    .child(subtitle),
                            )
                        }),
                )
                .when(is_local, |this| {
                    this.child(
                        div()
                            .flex_none()
                            .opacity(0.75)
                            .group_hover(card_group, |el| el.opacity(1.0))
                            .child(
                                Button::new(("file-card-reveal", ix * 64 + n))
                                    .ghost()
                                    .xsmall()
                                    .text_color(theme.muted_foreground)
                                    .app_icon(IconName::FolderOpen)
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        cx.reveal_path(&reveal_path);
                                    })
                                    .app_tooltip(reveal_tooltip),
                            ),
                    )
                })
        }))
        .into_any_element()
}

/// One rendered attachment where the local pixel source (`display`, e.g. a
/// cached copy of a remote image) may differ from the logical file `target`
/// opened in the Preview surface when clicked.
#[derive(Clone, Debug)]
pub(super) struct AttachmentItem {
    pub display: PathBuf,
    pub target: PathBuf,
}

impl AttachmentItem {
    pub(super) fn same(path: PathBuf) -> Self {
        Self {
            display: path.clone(),
            target: path,
        }
    }
}

/// Render image and file attachments for a message:
/// - Single image: natural aspect ratio fitted inside `max_single`, rounded,
///   no border and no inner padding.
/// - Multiple images: uniform tiled grid (`ObjectFit::Cover`), rounded, no
///   border and no inner padding.
/// - Non-image files (and remote images still loading): compact file pills.
#[allow(clippy::too_many_arguments)]
pub(super) fn render_attachment_items(
    id_prefix: &'static str,
    ix: usize,
    items: &[AttachmentItem],
    align_end: bool,
    max_single: (f32, f32),
    machine: Option<String>,
    panel: WeakEntity<AgentPanel>,
    theme: &gpui_kit::component::Theme,
) -> AnyElement {
    let images: Vec<(usize, &AttachmentItem)> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| is_image_path(&item.display))
        .collect();
    let files: Vec<(usize, &AttachmentItem)> = items
        .iter()
        .enumerate()
        .filter(|(_, item)| !is_image_path(&item.display))
        .collect();

    let image_block: Option<AnyElement> = match images.as_slice() {
        [] => None,
        [(n, item)] => {
            let open_path = item.target.clone();
            let panel = panel.clone();
            let machine = machine.clone();
            let dims = cached_image_dimensions(&item.display);
            let (w, h, fit) = match dims {
                Some(d) => {
                    let (rw, rh) = fit_image_dimensions(d, max_single.0, max_single.1);
                    (px(rw), px(rh), ObjectFit::Cover)
                }
                None => (px(max_single.0.min(240.)), px(max_single.1.min(180.)), ObjectFit::Contain),
            };
            Some(
                div()
                    .id((id_prefix, ix * 64 + *n))
                    .w(w)
                    .h(h)
                    .flex_none()
                    .rounded(px(12.))
                    .overflow_hidden()
                    .cursor_pointer()
                    .child(img(item.display.clone()).size_full().object_fit(fit))
                    .on_click(move |_, _, cx| {
                        let _ = panel.update(cx, |_, cx| {
                            cx.emit(AgentPanelEvent::OpenFile {
                                machine: machine.clone(),
                                path: open_path.clone(),
                            });
                        });
                    })
                    .context_menu(copy_image_menu(item.display.clone()))
                    .into_any_element(),
            )
        }
        many => {
            const GAP: f32 = 6.;
            let (cols, tile) = if many.len() == 2 || many.len() == 4 { (2, 160.) } else { (3, 132.) };
            let grid_max_w = px(cols as f32 * tile + (cols - 1) as f32 * GAP);
            Some(
                div()
                    .max_w(grid_max_w)
                    .flex()
                    .flex_wrap()
                    .when(align_end, |this| this.justify_end())
                    .gap(px(GAP))
                    .children(many.iter().map(|(n, item)| {
                        let open_path = item.target.clone();
                        let panel = panel.clone();
                        let machine = machine.clone();
                        div()
                            .id((id_prefix, ix * 64 + *n))
                            .size(px(tile))
                            .flex_none()
                            .rounded(px(10.))
                            .overflow_hidden()
                            .cursor_pointer()
                            .child(img(item.display.clone()).size_full().object_fit(ObjectFit::Cover))
                            .on_click(move |_, _, cx| {
                                let _ = panel.update(cx, |_, cx| {
                                    cx.emit(AgentPanelEvent::OpenFile {
                                        machine: machine.clone(),
                                        path: open_path.clone(),
                                    });
                                });
                            })
                            .context_menu(copy_image_menu(item.display.clone()))
                    }))
                    .into_any_element(),
            )
        }
    };

    let file_block: Option<AnyElement> = (!files.is_empty()).then(|| {
        div()
            .flex()
            .flex_wrap()
            .when(align_end, |this| this.justify_end())
            .gap(layout::SPACE_2)
            .children(files.into_iter().map(|(n, item)| {
                let open_path = item.target.clone();
                let panel = panel.clone();
                let machine = machine.clone();
                div()
                    .id((id_prefix, ix * 64 + n))
                    .h(px(32.))
                    .max_w(px(260.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .rounded(layout::RADIUS)
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary)
                    .cursor_pointer()
                    .child(file_label(&item.target, theme))
                    .on_click(move |_, _, cx| {
                        let _ = panel.update(cx, |_, cx| {
                            cx.emit(AgentPanelEvent::OpenFile {
                                machine: machine.clone(),
                                path: open_path.clone(),
                            });
                        });
                    })
            }))
            .into_any_element()
    });

    div()
        .max_w(relative(if align_end { 0.82 } else { 0.80 }))
        .flex()
        .flex_col()
        .when(align_end, |this| this.items_end())
        .when(!align_end, |this| this.items_start())
        .gap(layout::SPACE_2)
        .children(image_block)
        .children(file_block)
        .into_any_element()
}

/// An info mark under a finished turn: pointing at it shows the tokens the
/// turn took. Amber when the turn sent the conversation again instead of
/// reading it from the cache, which the tooltip explains.
fn render_turn_usage(end: usize, usage: TurnUsage, miss: Option<(u64, CacheMiss)>, cx: &App) -> AnyElement {
    let theme = cx.theme().clone();
    let warn = miss.is_some();
    div()
        .id(("turn-usage", end))
        .size(layout::CONTROL)
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .when(warn, |this| this.text_color(theme.warning))
        .hover(|this| this.bg(theme.list_hover))
        .child(Icon::new(if warn { IconName::CircleAlert } else { IconName::Info }).size(ICON))
        .tooltip(move |window, cx| {
            gpui_kit::component::tooltip::Tooltip::element(move |_, cx: &mut App| {
                let theme = cx.theme().clone();
                let row = |label: String, value: String| {
                    div()
                        .flex()
                        .justify_between()
                        .gap(layout::SPACE_4)
                        .child(div().text_color(theme.muted_foreground).child(label))
                        .child(value)
                };
                let sub_row = |label: String, value: String| {
                    div()
                        .pl(layout::SPACE_3)
                        .flex()
                        .justify_between()
                        .gap(layout::SPACE_4)
                        .text_color(theme.muted_foreground)
                        .child(label)
                        .child(value)
                };
                let total_input = usage.total_input();
                let cache_write = usage.cache_write.unwrap_or(0);
                let has_cache_breakdown = usage.cache_read > 0 || cache_write > 0;
                let cache_read_value = match usage.hit_rate() {
                    Some(rate) => format!("{} ({:.0}%)", format_tokens(usage.cache_read), rate * 100.),
                    None => format_tokens(usage.cache_read),
                };
                let has_meta = usage.requests.is_some() || usage.context.is_some();
                div()
                    .max_w(px(300.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .text_size(TEXT)
                    .child(row(t("Input").into(), format_tokens(total_input)))
                    .when(has_cache_breakdown && usage.input > 0, |this| {
                        this.child(sub_row(t("Uncached").into(), format_tokens(usage.input)))
                    })
                    .when(usage.cache_read > 0, |this| {
                        this.child(sub_row(t("Cache read").into(), cache_read_value))
                    })
                    .when(cache_write > 0, |this| {
                        this.child(sub_row(t("Cache write").into(), format_tokens(cache_write)))
                    })
                    .child(row(t("Output").into(), format_tokens(usage.output)))
                    .when(has_meta, |this| {
                        this.child(
                            div()
                                .mt(layout::SPACE_1)
                                .pt(layout::SPACE_1)
                                .border_t_1()
                                .border_color(theme.border)
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .when_some(usage.requests, |this, n| {
                                    this.child(row(t("Requests").into(), n.to_string()))
                                })
                                .when_some(usage.context, |this, tokens| {
                                    this.child(row(t("Current context").into(), format_tokens(tokens)))
                                }),
                        )
                    })
                    .when_some(miss, |this, (sent, why)| {
                        this.child(
                            div()
                                .mt(layout::SPACE_1)
                                .pt(layout::SPACE_1)
                                .border_t_1()
                                .border_color(theme.border)
                                .text_color(theme.warning)
                                .child(cache_miss_text(sent, why)),
                        )
                    })
            })
            .build(window, cx)
        })
        .into_any_element()
}

/// Split a transcript into turns at each user message.
fn split_turns(items: &[ChatItem]) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    let mut body: Vec<usize> = Vec::new();
    let mut user: Option<usize> = None;
    let close = |user: Option<usize>, body: &mut Vec<usize>, turns: &mut Vec<Turn>| {
        if user.is_none() && body.is_empty() {
            return;
        }
        turns.push(Turn::from_body(items, user, body));
        body.clear();
    };
    for (ix, item) in items.iter().enumerate() {
        if matches!(item, ChatItem::User(_)) {
            close(user, &mut body, &mut turns);
            user = Some(ix);
        } else {
            body.push(ix);
        }
    }
    close(user, &mut body, &mut turns);
    turns
}

/// "Worked for 6m 21s".
fn worked_for(ms: Option<u64>) -> String {
    let Some(ms) = ms else { return t("Worked").into() };
    let secs = (ms + 500) / 1000;
    match secs {
        0 => tf("Worked for {s}s", &[("s", "1".into())]),
        1..60 => tf("Worked for {s}s", &[("s", secs.to_string())]),
        60..3600 => tf("Worked for {m}m {s}s", &[("m", (secs / 60).to_string()), ("s", (secs % 60).to_string())]),
        _ => tf("Worked for {h}h {m}m", &[("h", (secs / 3600).to_string()), ("m", (secs % 3600 / 60).to_string())]),
    }
}

/// Normalize legacy or raw ACP tool titles (such as `File src/foo.rs` or raw
/// shell commands saved before structured parsing) into canonical tool kinds.
fn canonical_tool<'a>(title: &'a str, detail: Option<&'a str>) -> (&'a str, Option<&'a str>) {
    if detail.is_none() {
        if let Some(rest) = title
            .strip_prefix("File ")
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('\n'))
        {
            if is_image_path(std::path::Path::new(rest)) {
                return ("View image", Some(rest));
            }
            return ("Read", Some(rest));
        }
        if crate::threads::looks_like_shell_command(title) {
            return ("Run", Some(title));
        }
    }
    (title, detail)
}

/// A tool call as one line of text, the way Codex reads: "Ran cargo test".
fn tool_line(
    title: &str,
    detail: Option<&str>,
    running: bool,
    project: Option<&std::path::Path>,
) -> (IconName, String) {
    let (title, detail) = canonical_tool(title, detail);
    let detail = detail.map(|d| d.lines().next().unwrap_or("").trim()).unwrap_or("");
    // Paths inside the project read better relative to it; pasted images in
    // `.codeany/images/` read better as their filename than `../../.codeany/...`.
    let short = if title == "View image" && (detail.contains(".codeany/images/") || detail.contains(r".codeany\images\")) {
        crate::paths::remote_file_name(std::path::Path::new(detail))
            .unwrap_or_else(|| detail.to_string())
    } else {
        project
            .and_then(|root| crate::paths::remote_strip_prefix(std::path::Path::new(detail), root))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| detail.to_string())
    };
    // Each verb has its own key with and without the detail, so every
    // language places the detail where it reads naturally.
    let with = |(alone, with_detail): (&'static str, &'static str), rest: &str| {
        if rest.is_empty() { t(alone).to_string() } else { tf(with_detail, &[("detail", rest.to_string())]) }
    };
    let pick = |running_pair, done_pair| if running { running_pair } else { done_pair };
    match title {
        "Run" => (IconName::SquareTerminal, with(pick(("Running", "Running {detail}"), ("Ran", "Ran {detail}")), &short)),
        "Edit" => (IconName::FilePen, with(pick(("Editing", "Editing {detail}"), ("Edited", "Edited {detail}")), &short)),
        "Read" => (IconName::FileText, with(pick(("Reading", "Reading {detail}"), ("Read", "Read {detail}")), &short)),
        "Search" => (
            IconName::Search,
            with(pick(("Searching for", "Searching for {detail}"), ("Searched for", "Searched for {detail}")), &short),
        ),
        "Web" if detail.starts_with("http") => {
            (IconName::Globe, with(pick(("Fetching", "Fetching {detail}"), ("Fetched", "Fetched {detail}")), detail))
        }
        "Web" => (
            IconName::Globe,
            with(
                pick(
                    ("Searching the web for", "Searching the web for {detail}"),
                    ("Searched the web for", "Searched the web for {detail}"),
                ),
                detail,
            ),
        ),
        "Computer" if detail.is_empty() => (IconName::Monitor, t("Used the computer").into()),
        "Browser" if detail.is_empty() => (IconName::Globe, t("Used the browser").into()),
        "Computer" => (IconName::Monitor, detail.to_string()),
        "Browser" => (IconName::Globe, detail.to_string()),
        "Update todos" => (IconName::ListTodo, t("Updated todos").into()),
        "Generate image" => (IconName::Image, t(if running { "Generating image" } else { "Generated image" }).into()),
        "View image" => (IconName::Image, with(pick(("Viewing", "Viewing {detail}"), ("Viewed", "Viewed {detail}")), &short)),
        // A tool we do not know by name: its own name, untranslated.
        other => {
            let label = tool_title_preview(other);
            let text = if detail.is_empty() { label } else { format!("{label} {detail}") };
            (IconName::Wrench, text)
        }
    }
}

fn tool_title_preview(title: &str) -> String {
    title.lines().next().unwrap_or_default().trim().to_owned()
}

fn clean_thinking_line(line: &str) -> String {
    let mut s = line.trim();
    if s.starts_with('#') {
        s = s.trim_start_matches('#').trim();
    }
    if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")).or_else(|| s.strip_prefix("> ")) {
        s = rest.trim();
    }
    if let Some(rest) = s.strip_prefix("**").and_then(|r| r.strip_suffix("**")) {
        s = rest.trim();
    }
    s.chars().take(120).collect()
}

fn latest_thinking_heading(text: &str) -> Option<String> {
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("**").and_then(|s| s.strip_suffix("**")) {
            let inner = rest.trim().trim_end_matches(|c| c == ':' || c == '：');
            if !inner.is_empty() && inner.chars().count() <= 56 {
                return Some(inner.to_string());
            }
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            let heading = trimmed[hashes + 1..].trim();
            if !heading.is_empty() && heading.chars().count() <= 56 {
                return Some(heading.to_string());
            }
        }
    }
    None
}

/// Concise preview for a `ChatItem::Thinking` row: while streaming, tracks the
/// latest heading or line so ongoing reasoning visibly advances; once settled,
/// shows the first non-empty line.
fn thinking_preview(text: &str, streaming: bool) -> String {
    if streaming {
        if let Some(heading) = latest_thinking_heading(text) {
            return heading;
        }
        if let Some(last) = text.lines().rev().map(clean_thinking_line).find(|l| !l.is_empty()) {
            return last;
        }
    }
    text.lines()
        .map(clean_thinking_line)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
}

fn clip_status(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", head.trim_end())
    } else {
        head
    }
}

/// Dynamic status text for the live shimmer line at the bottom of a running turn.
fn live_turn_status(items: &[ChatItem], turn: Option<&Turn>, project: Option<&std::path::Path>) -> String {
    let Some(turn) = turn.filter(|t| t.end.is_none()) else {
        return t("Working…").into();
    };
    let start = turn.user.map_or(0, |u| u + 1).min(items.len());
    let slice = &items[start..];

    // 1. Any currently running tool call takes priority.
    if let Some((title, detail)) = slice.iter().rev().find_map(|item| match item {
        ChatItem::Tool { title, detail, status: ToolStatus::Running, .. } => {
            Some((title.as_str(), detail.as_deref()))
        }
        _ => None,
    }) {
        let (_, line) = tool_line(title, detail, true, project);
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return clip_status(trimmed, 68);
        }
    }

    // 2. Otherwise inspect the latest item in the active turn.
    for item in slice.iter().rev() {
        match item {
            ChatItem::Assistant(text) if !without_control_lines(text).trim().is_empty() => {
                return t("Replying…").into();
            }
            ChatItem::Thinking(text) => {
                if let Some(heading) = latest_thinking_heading(text) {
                    return clip_status(&format!("{} · {heading}", t("Thought")), 68);
                }
                return t("Thinking…").into();
            }
            ChatItem::Plan(entries) => {
                if let Some(step) = entries
                    .iter()
                    .find(|e| matches!(e.status.as_str(), "in_progress" | "running" | "active"))
                    .map(|e| e.content.trim())
                    .filter(|s| !s.is_empty())
                {
                    return clip_status(step, 68);
                }
            }
            ChatItem::Tool { .. } => {
                if let Some(step) = slice.iter().rev().find_map(|i| match i {
                    ChatItem::Plan(entries) => entries
                        .iter()
                        .find(|e| matches!(e.status.as_str(), "in_progress" | "running" | "active"))
                        .map(|e| e.content.trim())
                        .filter(|s| !s.is_empty()),
                    _ => None,
                }) {
                    return clip_status(step, 68);
                }
                return t("Analyzing results…").into();
            }
            _ => {}
        }
    }

    t("Working…").into()
}

/// "Read files, ran commands, searched the web", the failures, and an icon.
fn summarize_group(items: &[ChatItem], ixs: &[usize]) -> (String, usize, IconName) {
    // Each kind of tool, in order of first use, with how many times it ran.
    let mut kinds: Vec<(&str, usize)> = Vec::new();
    let mut failed = 0;
    for &ix in ixs {
        if let ChatItem::Tool { title, detail, status, .. } = &items[ix] {
            let (kind, _) = canonical_tool(title, detail.as_deref());
            // Commands exiting non-zero are routine; see `render_item`.
            if *status == ToolStatus::Failed && kind != "Run" {
                failed += 1;
            }
            match kinds.iter_mut().find(|(existing, _)| *existing == kind) {
                Some((_, count)) => *count += 1,
                None => kinds.push((kind, 1)),
            }
        }
    }
    let counted = |n: usize, one: &'static str, many: &'static str| {
        if n == 1 { t(one).to_string() } else { tf(many, &[("n", n.to_string())]) }
    };
    let mut parts: Vec<String> = Vec::new();
    for &(kind, n) in &kinds {
        let part = match kind {
            "Run" => counted(n, "ran 1 command", "ran {n} commands"),
            "Edit" => counted(n, "edited 1 file", "edited {n} files"),
            "Read" => counted(n, "read 1 file", "read {n} files"),
            "Search" => counted(n, "searched 1 time", "searched {n} times"),
            "Generate image" => counted(n, "generated 1 image", "generated {n} images"),
            "View image" => counted(n, "viewed 1 image", "viewed {n} images"),
            "Web" => t("searched the web").to_string(),
            "Computer" => t("used the computer").to_string(),
            "Browser" => t("used the browser").to_string(),
            "Update todos" => t("updated todos").to_string(),
            other => tool_title_preview(other),
        };
        if !parts.contains(&part) {
            parts.push(part);
        }
    }
    let kinds: Vec<&str> = kinds.iter().map(|(kind, _)| *kind).collect();
    let icon = match kinds.first().copied() {
        Some("Computer") => IconName::Monitor,
        Some("Browser") | Some("Web") => IconName::Globe,
        Some("Edit") => IconName::FilePen,
        Some("Read") => IconName::FileText,
        Some("View image") | Some("Generate image") => IconName::Image,
        Some("Run") => IconName::SquareTerminal,
        _ => IconName::Search,
    };
    (capitalize(&parts.join(t(", "))), failed, icon)
}

#[cfg(test)]
mod group_tests {
    use super::{Block, fit_image_dimensions, group_items, split_turns, summarize_group, tool_line, worked_for};
    use crate::threads::{ChatItem, ToolStatus};

    #[test]
    fn pending_prompt_placement_shows_sending_and_failed_in_transcript() {
        use super::{PromptState, show_pending_in_transcript};
        assert!(show_pending_in_transcript(&PromptState::Sending));
        assert!(show_pending_in_transcript(&PromptState::Accepted { queued: false }));
        assert!(show_pending_in_transcript(&PromptState::Failed("network error".into())));
        assert!(!show_pending_in_transcript(&PromptState::Waiting));
        assert!(!show_pending_in_transcript(&PromptState::Accepted { queued: true }));
    }

    #[test]
    fn fit_image_dimensions_preserves_aspect_ratio_without_upscaling() {
        // Wide banner fits max_w with matching slim height (no vertical padding).
        assert_eq!(fit_image_dimensions((1600, 180), 360., 260.), (360., 41.));
        // Tall portrait fits max_h with matching slim width.
        assert_eq!(fit_image_dimensions((600, 1200), 360., 260.), (130., 260.));
        // Standard 4:3 fits within both bounds.
        assert_eq!(fit_image_dimensions((1200, 900), 360., 260.), (347., 260.));
        // Small images are never upscaled.
        assert_eq!(fit_image_dimensions((80, 60), 360., 260.), (80., 60.));
    }

    #[test]
    fn private_chat_resolves_a_runnable_agent_before_its_first_send() {
        use super::{AgentInfo, Thread, needs_private_agent_choice, private_chat_selection};
        let agent = |id: &str, available: bool| -> AgentInfo {
            serde_json::from_value(serde_json::json!({"id":id,"available":available})).unwrap()
        };
        let detected = [agent("claude", false), agent("codex", true), agent("gemini", true)];
        let enabled = ["claude", "codex", "gemini"].map(String::from);
        let mut chat = Thread::new(None, "claude".into(), "ask".into());
        chat.bot = Some("reviewer".into());
        chat.model = Some("opus".into());
        chat.effort = Some("high".into());
        assert_eq!(private_chat_selection(&chat, None, &enabled, None), (None, None, None));
        assert_eq!(private_chat_selection(&chat, Some(&detected[..1]), &enabled, None), (None, None, None));
        assert_eq!(private_chat_selection(&chat, Some(&detected), &[], None), (None, None, None));
        let offered = private_chat_selection(&chat, Some(&detected), &enabled, Some("gemini"));
        assert_eq!(offered, (Some("gemini".into()), None, None));
        assert!(needs_private_agent_choice(&chat, offered.0.as_deref()));
        chat.agent.clear();
        assert!(!needs_private_agent_choice(&chat, Some("codex")));
        assert_eq!(private_chat_selection(&chat, Some(&detected), &enabled, None), (Some("codex".into()), None, None));
        chat.agent = "codex".into();
        chat.model = Some("chosen".into());
        let selected = private_chat_selection(&chat, Some(&detected), &[], Some("gemini"));
        assert_eq!(selected, (Some("codex".into()), Some("chosen".into()), Some("high".into())));
        assert!(!needs_private_agent_choice(&chat, selected.0.as_deref()));
    }

    #[test]
    fn private_chat_tab_keeps_the_bot_identity_while_its_topic_runs() {
        use super::{ChatTab, ChatTabIcon, Shared};
        use crate::bots::{Bot, Chat};
        use crate::threads::{Store, Thread};

        let bot = Bot::new("Reviewer".into(), "🦉".into(), "claude".into(), "ask".into());
        let mut chat = Thread::new(None, "claude".into(), "ask".into());
        let mut topic = Thread::new(None, "codex".into(), "ask".into());
        let (chat_id, topic_id) = (chat.id, topic.id);
        chat.bot = Some(bot.id.clone());
        chat.title = "Old bot name".into();
        chat.group = Some(Chat {
            bots: vec![bot.id.clone()],
            members: [(bot.id.clone(), topic_id)].into(),
            ..Default::default()
        });
        topic.bot = Some(bot.id.clone());
        topic.member_of = Some(chat_id);
        topic.title = "Investigate the timeout".into();
        let bot_id = bot.id.clone();
        let mut state = Shared::new(Store::default());
        state.store.bots.push(bot);
        state.store.threads.extend([chat, topic]);

        for running in [false, true] {
            if running {
                state.running.insert(topic_id);
            }
            let tab = ChatTab::from_thread(Some(chat_id), &state);
            assert_eq!(tab.title, "Reviewer");
            assert_eq!(tab.running, running);
            assert!(matches!(tab.icon, ChatTabIcon::Bot { id, avatar } if id == bot_id && avatar == "🦉"));
        }

        let tab = ChatTab::from_thread(Some(topic_id), &state);
        assert_eq!(tab.title, "Investigate the timeout");
        assert!(matches!(tab.icon, ChatTabIcon::Agent(agent) if agent == "codex"));
    }

    #[test]
    fn group_chat_tab_keeps_the_group_identity_while_a_member_runs() {
        use super::{ChatTab, ChatTabIcon, Shared};
        use crate::bots::{Chat, Group};
        use crate::threads::{Store, Thread};

        let bot = "reviewer".to_string();
        let group = Group::new("Review team".into(), vec![bot.clone()], None);
        let mut chat = Thread::new(None, String::new(), "ask".into());
        let mut member = Thread::new(None, "codex".into(), "ask".into());
        let chat_id = chat.id;
        let member_id = member.id;
        chat.title = "Old group name".into();
        chat.group = Some(Chat {
            group: Some(group.id.clone()),
            bots: group.bots.clone(),
            members: [(bot.clone(), member_id)].into(),
            ..Default::default()
        });
        member.bot = Some(bot);
        member.member_of = Some(chat_id);
        let mut state = Shared::new(Store::default());
        state.store.groups.push(group);
        state.store.threads.extend([chat, member]);

        let tab = ChatTab::from_thread(Some(chat_id), &state);
        assert_eq!(tab.title, "Review team");
        assert!(!tab.running);

        state.store.groups[0].name = "Design review".into();
        state.running.insert(member_id);
        let tab = ChatTab::from_thread(Some(chat_id), &state);
        assert_eq!(tab.title, "Design review");
        assert!(tab.running);
        assert!(matches!(tab.icon, ChatTabIcon::Group(id) if id == chat_id));
    }

    #[test]
    fn message_bold_before_chinese_prose() {
        use crate::style::normalize_markdown_bold;

        let source = "- **已暂停：**每天检查\n- **周一 09:00 可能有两个任务：**10 月 26 日创建";
        let expected = "- **已暂停：** 每天检查\n- **周一 09:00 可能有两个任务：** 10 月 26 日创建";
        assert_eq!(normalize_markdown_bold(source), expected);
        for source in [
            "`**已暂停：**每天`",
            "```text\n**已暂停：**每天\n```",
            r"\**已暂停：**每天",
            "**已暂停：** 每天",
        ] {
            assert_eq!(normalize_markdown_bold(source), source);
        }
    }

    fn tool(title: &str, status: ToolStatus) -> ChatItem {
        ChatItem::Tool {
            id: "c".into(),
            title: title.into(),
            detail: None,
            path: None,
            output: None,
            status,
            code: None,
            images: Vec::new(),
        }
    }

    fn allowed() -> ChatItem {
        ChatItem::Approval {
            request_id: "r".into(),
            title: "Allow Computer Use to use \"Music\"?".into(),
            detail: None,
            options: Vec::new(),
            decision: Some("allow_session".into()),
        }
    }

    #[test]
    fn approvals_disappear_and_tool_runs_fold() {
        let items = vec![
            ChatItem::User("play".into()),
            allowed(),
            tool("Computer", ToolStatus::Done),
            allowed(),
            tool("Run", ToolStatus::Failed),
            ChatItem::Assistant("done".into()),
            allowed(),
            tool("Run", ToolStatus::Done),
        ];
        let all: Vec<usize> = (0..items.len()).collect();
        let blocks = group_items(&items, &all);
        assert_eq!(blocks[0], Block::Single(0));
        let Block::Group(ixs) = &blocks[1] else { panic!("tools should fold") };
        assert_eq!(ixs, &vec![1, 2, 3, 4]);
        assert_eq!(blocks[2], Block::Single(5));
        // A lone tool stays a single line and its approval is dropped.
        assert_eq!(blocks[3], Block::Single(7));
        assert_eq!(blocks.len(), 4);

        let (summary, failed, _) = summarize_group(&items, ixs);
        assert_eq!(summary, "Used the computer, ran 1 command");
        // A command exiting non-zero is not counted as a failure.
        assert_eq!(failed, 0);
    }

    #[test]
    fn multiline_tool_titles_stay_on_one_line() {
        let title = "Run python -c\nprint('hello')\nprint('world')";
        let (_, label) = tool_line(title, None, false, None);
        assert_eq!(label, "Run python -c");
        let items = [tool(title, ToolStatus::Done), tool("Read", ToolStatus::Done)];
        assert_eq!(summarize_group(&items, &[0, 1]).0, "Run python -c, read 1 file");
    }

    #[test]
    fn finished_turns_fold_their_work_and_keep_the_answer() {
        let items = vec![
            ChatItem::User("q".into()),
            ChatItem::Assistant("I'll look.".into()),
            tool("Read", ToolStatus::Done),
            tool("Run", ToolStatus::Done),
            ChatItem::Assistant("Answer".into()),
            ChatItem::TurnEnd { ms: Some(381_000), at: None, usage: None },
            ChatItem::User("next".into()),
            ChatItem::Assistant("Working on it".into()),
        ];
        let turns = split_turns(&items);
        assert_eq!(turns.len(), 2);
        assert_eq!((turns[0].user, &turns[0].work, &turns[0].visible), (Some(0), &vec![1, 2, 3, 5], &vec![4]));
        assert_eq!(turns[0].end, Some(5));
        assert_eq!(turns[0].copyable_answer(&items), Some((4, "Answer".into())));
        assert_eq!(worked_for(turns[0].ms), "Worked for 6m 21s");
        assert_eq!(turns[1].end, None);
    }

    #[test]
    fn control_lines_accept_streamed_prefixes_and_filter_each_marker_once() {
        use super::without_control_lines;
        for fragment in ["<remember", "a <remember-example> tag"] {
            assert_eq!(without_control_lines(fragment), fragment);
        }
        assert_eq!(without_control_lines("answer\n<remember>part of a note"), "answer");
        assert_eq!(
            without_control_lines("answer\n[MODE_UPDATE] yolo\n<remember scope=\"me\">private</remember>\n<new-topic/>"),
            "answer",
        );
    }

    #[test]
    fn member_work_uses_absolute_indices_and_keeps_the_public_reply_separate() {
        let mut approval = allowed();
        if let ChatItem::Approval { decision, .. } = &mut approval { *decision = None; }
        let mut image = tool("Generate image", ToolStatus::Done);
        if let ChatItem::Tool { images, .. } = &mut image { images.push("picture.png".into()); }
        let items = [
            tool("Read", ToolStatus::Done),
            ChatItem::User("chat prompt with history".into()),
            ChatItem::Thinking("thinking".into()),
            ChatItem::Assistant("<remember>private</remember>".into()),
            tool("Run", ToolStatus::Done),
            approval,
            image,
            ChatItem::Assistant("published separately".into()),
            ChatItem::Error("reported by the chat".into()),
            ChatItem::TurnEnd { ms: Some(42), at: None, usage: None },
            tool("Read", ToolStatus::Done),
        ];
        let turn = super::Turn::member_work(&items, 1..10).unwrap();
        assert_eq!(turn.work, [2, 4, 9]);
        assert_eq!(turn.visible, [5, 6]);
        assert_eq!((turn.user, turn.end, turn.ms), (None, Some(9), Some(42)));
        assert!(turn.copyable_answer(&items).is_none());
        assert!(super::Turn::member_work(&items, 7..10).is_none());
        assert!(super::Turn::member_work(&[allowed()], 0..usize::MAX).is_none());
    }

    #[test]
    fn finished_turns_keep_usage_without_a_copyable_answer() {
        let usage = crate::threads::TurnUsage { output: 11, ..Default::default() };
        for item in [
            tool("Run", ToolStatus::Done),
            ChatItem::Error("failed".into()),
            ChatItem::Assistant("[MODE_UPDATE] yolo".into()),
        ] {
            let items = [ChatItem::User("go".into()), item, ChatItem::TurnEnd { ms: None, at: None, usage: Some(usage) }];
            let turns = split_turns(&items);
            let end = turns[0].end.expect("a finished turn has a footer");
            assert!(matches!(items[end], ChatItem::TurnEnd { usage: Some(u), .. } if u == usage));
            assert_eq!(turns[0].copyable_answer(&items), None);
        }
    }

    #[test]
    fn tool_lines_read_like_sentences() {
        let root = std::path::Path::new("/p");
        assert_eq!(tool_line("Run", Some("cargo test\nmore"), false, None).1, "Ran cargo test");
        assert_eq!(tool_line("Read", Some("/p/src/main.rs"), false, Some(root)).1, "Read src/main.rs");
        assert_eq!(tool_line("Web", Some("\"RouteAny\" router"), false, None).1, "Searched the web for \"RouteAny\" router");
        assert_eq!(tool_line("Computer", Some("Play the song"), false, None).1, "Play the song");
    }

    #[test]
    fn legacy_acp_tools_summarize_and_format_like_codex() {
        let items = vec![
            tool("File ../../.codeany/images/paste-a.png", ToolStatus::Done),
            tool("File ../../.codeany/images/paste-b.png", ToolStatus::Done),
            tool("rg -n \"secondary\" src/style.rs", ToolStatus::Failed),
            tool("File src/agent_panel.rs", ToolStatus::Done),
            tool("File src/themes.rs", ToolStatus::Done),
        ];
        assert_eq!(
            tool_line("File ../../.codeany/images/paste-a.png", None, false, None).1,
            "Viewed paste-a.png",
        );
        assert_eq!(
            tool_line("rg -n \"secondary\" src/style.rs", None, false, None).1,
            "Ran rg -n \"secondary\" src/style.rs",
        );
        assert_eq!(
            tool_line("File src/agent_panel.rs", None, false, None).1,
            "Read src/agent_panel.rs",
        );
        let (summary, failed, _) = summarize_group(&items, &[0, 1, 2, 3, 4]);
        assert_eq!(summary, "Viewed 2 images, ran 1 command, read 2 files");
        assert_eq!(failed, 0);
    }

    #[test]
    fn thinking_separates_tool_batches_and_updates_live_status() {
        use super::{live_turn_status, thinking_preview};

        let items = vec![
            ChatItem::User("check theme".into()),
            tool("Read", ToolStatus::Done),
            tool("Read", ToolStatus::Done),
            ChatItem::Thinking("\n**Checking button background**\nInspecting secondary tokens".into()),
            ChatItem::Tool {
                id: "c3".into(),
                title: "Run".into(),
                detail: Some("rg -n secondary src/style.rs".into()),
                path: None,
                output: None,
                status: ToolStatus::Running,
                code: None,
                images: Vec::new(),
            },
        ];
        let body: Vec<usize> = (1..items.len()).collect();
        let blocks = group_items(&items, &body);
        assert_eq!(blocks, vec![Block::Group(vec![1, 2]), Block::Single(3), Block::Single(4)]);

        assert_eq!(
            thinking_preview("\n**Checking button background**\nInspecting secondary tokens", true),
            "Checking button background",
        );
        assert_eq!(
            thinking_preview("\nFirst line\nSecond line", false),
            "First line",
        );
        assert_eq!(
            thinking_preview("\nFirst line\nSecond line", true),
            "Second line",
        );

        let turns = split_turns(&items);
        assert_eq!(
            live_turn_status(&items, turns.last(), None),
            "Running rg -n secondary src/style.rs",
        );

        // After the tool finishes, status transitions to analyzing results.
        let mut done_items = items.clone();
        if let ChatItem::Tool { status, .. } = &mut done_items[4] {
            *status = ToolStatus::Done;
        }
        let done_turns = split_turns(&done_items);
        assert_eq!(
            live_turn_status(&done_items, done_turns.last(), None),
            "Analyzing results…",
        );

        // When Thinking is newest, status shows the heading.
        let thinking_items = items[..4].to_vec();
        let thinking_turns = split_turns(&thinking_items);
        assert_eq!(
            live_turn_status(&thinking_items, thinking_turns.last(), None),
            "Thought · Checking button background",
        );
    }

    #[test]
    fn bot_composer_expands_and_collapses_without_oscillating() {
        use super::next_bot_composer_expanded;

        // Empty or short single-line input stays in the pill.
        assert!(!next_bot_composer_expanded(false, "", false, 1, true));
        assert!(!next_bot_composer_expanded(false, "hello", false, 1, true));

        // Explicit newline, soft-wrap, or attachments expand into the card.
        assert!(next_bot_composer_expanded(false, "hello\nworld", false, 2, false));
        assert!(next_bot_composer_expanded(false, "long line", false, 2, false));
        assert!(next_bot_composer_expanded(false, "", true, 1, true));

        // Once expanded, widening the textarea can reduce wrap_rows back to 1;
        // stay expanded until the text fits comfortably within single-line width.
        assert!(next_bot_composer_expanded(true, "long line", false, 1, false));
        assert!(!next_bot_composer_expanded(true, "short", false, 1, true));

        // Clearing text always collapses back to the pill when no files remain.
        assert!(!next_bot_composer_expanded(true, "", false, 1, false));
    }

    #[test]
    fn external_drop_accepts_only_files() {
        use super::{can_drop_composer_attachment, droppable_attachment_paths};
        use gpui_kit::ExternalPaths;

        let dir = std::env::temp_dir().join(format!("codeany-drop-test-{}", uuid::Uuid::new_v4()));
        let nested = dir.join("folder");
        std::fs::create_dir_all(&nested).unwrap();
        let file_a = dir.join("notes.txt");
        let file_b = dir.join("shot.png");
        let missing = dir.join("missing.txt");
        std::fs::write(&file_a, b"hi").unwrap();
        std::fs::write(&file_b, b"png").unwrap();

        assert_eq!(
            droppable_attachment_paths(&[nested.clone(), file_a.clone(), missing.clone(), file_b.clone()]),
            vec![file_a.clone(), file_b.clone()],
        );
        assert!(droppable_attachment_paths(&[nested.clone(), missing.clone()]).is_empty());

        let only_dir = ExternalPaths(smallvec::smallvec![nested.clone()]);
        assert!(!can_drop_composer_attachment(&only_dir));

        let mixed = ExternalPaths(smallvec::smallvec![nested, file_a]);
        assert!(can_drop_composer_attachment(&mixed));

        let unrelated = "not a file";
        assert!(!can_drop_composer_attachment(&unrelated));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidebar_projects_with_threads_come_first_and_keep_relative_order() {
        use super::{HashMap, PathBuf, prioritize_projects_with_threads};

        let mut projects = ["a", "z", "c", "b", "e", "f", "d"].map(PathBuf::from);
        let activity = HashMap::from([("z".into(), 0), ("b".into(), 50), ("d".into(), 100)]);
        assert_eq!(prioritize_projects_with_threads(&mut projects, &activity), 3);
        assert_eq!(projects, ["z", "b", "d", "a", "c", "e", "f"].map(PathBuf::from));
    }

    #[test]
    fn sidebar_projects_follow_first_and_last_visible_thread() {
        use super::{HashMap, PathBuf, prioritize_projects_with_threads};

        let order = ["a", "b"].map(PathBuf::from);
        let mut activity = HashMap::new();
        let sorted = |activity: &HashMap<PathBuf, u64>| {
            let mut projects = order.clone();
            let count = prioritize_projects_with_threads(&mut projects, activity);
            (projects, count)
        };
        assert_eq!(sorted(&activity), (order.clone(), 0));
        activity.insert("b".into(), 1);
        assert_eq!(sorted(&activity), (["b", "a"].map(PathBuf::from), 1));
        activity.insert("a".into(), 2);
        assert_eq!(sorted(&activity), (order.clone(), 2));
        activity.remove(&PathBuf::from("a"));
        assert_eq!(sorted(&activity), (["b", "a"].map(PathBuf::from), 1));
    }

    #[test]
    fn external_project_drop_accepts_only_dirs() {
        use super::{can_drop_project_folder, droppable_project_dirs};
        use gpui_kit::ExternalPaths;

        let dir = std::env::temp_dir().join(format!("codeany-project-drop-test-{}", uuid::Uuid::new_v4()));
        let folder_a = dir.join("alpha");
        let folder_b = dir.join("beta");
        std::fs::create_dir_all(&folder_a).unwrap();
        std::fs::create_dir_all(&folder_b).unwrap();
        let file_a = dir.join("notes.txt");
        let missing = dir.join("missing");
        std::fs::write(&file_a, b"hi").unwrap();

        assert_eq!(
            droppable_project_dirs(&[
                file_a.clone(),
                folder_a.clone(),
                missing.clone(),
                folder_a.clone(),
                folder_b.clone(),
            ]),
            vec![folder_a.clone(), folder_b.clone()],
        );
        assert!(droppable_project_dirs(&[file_a.clone(), missing.clone()]).is_empty());

        let only_file = ExternalPaths(smallvec::smallvec![file_a.clone()]);
        assert!(!can_drop_project_folder(&only_file));

        let mixed = ExternalPaths(smallvec::smallvec![file_a, folder_a]);
        assert!(can_drop_project_folder(&mixed));

        let unrelated = "not a folder";
        assert!(!can_drop_project_folder(&unrelated));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generation_scope_only_surfaces_files_and_images_created_in_this_turn() {
        use super::{TurnGenerationScope, extract_generated_links, generated_tool_images};

        let dir = std::env::temp_dir().join(format!("codeany-gen-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let doc = dir.join("说明.md");
        std::fs::write(&doc, "# 说明\n").unwrap();
        let img = dir.join("chart.png");
        image::RgbImage::new(4, 3).save(&img).unwrap();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // 1. Read-only tools (Read, View image, ls, open -R) do NOT qualify as mutating.
        let readonly_items = vec![
            ChatItem::Tool {
                id: "1".into(),
                title: "Read".into(),
                detail: Some("说明.md".into()),
                path: Some(doc.clone()),
                output: None,
                status: ToolStatus::Done,
                code: None,
                images: Vec::new(),
            },
            ChatItem::Tool {
                id: "2".into(),
                title: "View image".into(),
                detail: Some("chart.png".into()),
                path: Some(img.clone()),
                output: None,
                status: ToolStatus::Done,
                code: None,
                images: vec![img.clone()],
            },
            ChatItem::Tool {
                id: "3".into(),
                title: "Run".into(),
                detail: Some("open -R 说明.md".into()),
                path: None,
                output: None,
                status: ToolStatus::Done,
                code: None,
                images: Vec::new(),
            },
        ];
        assert!(generated_tool_images(&readonly_items[1]).is_empty());
        let ro_scope = TurnGenerationScope::from_slice(&readonly_items, Some(now), Some(2000), false);
        assert!(!ro_scope.has_mutating_tool);
        let (mut imgs, mut files) = (Vec::new(), Vec::new());
        extract_generated_links(
            "[说明.md](说明.md) ![chart](chart.png)",
            Some(&dir),
            ro_scope,
            &mut imgs,
            &mut files,
        );
        assert!(imgs.is_empty());
        assert!(files.is_empty());

        // 2. A mutating Run tool inside the turn window surfaces freshly created files & images.
        let mutating_items = vec![ChatItem::Tool {
            id: "4".into(),
            title: "Run".into(),
            detail: Some("python make_report.py".into()),
            path: None,
            output: None,
            status: ToolStatus::Done,
            code: None,
            images: Vec::new(),
        }];
        let gen_scope = TurnGenerationScope::from_slice(&mutating_items, Some(now), Some(5000), false);
        assert!(gen_scope.has_mutating_tool);
        extract_generated_links(
            "[说明.md](说明.md) ![chart](chart.png)",
            Some(&dir),
            gen_scope,
            &mut imgs,
            &mut files,
        );
        assert_eq!(imgs, vec![img]);
        assert_eq!(files, vec![doc.clone()]);

        // 3. Even with a mutating tool, files whose mtime is outside the turn window are ignored.
        let old_scope = TurnGenerationScope::from_slice(&mutating_items, Some(now.saturating_sub(3600)), Some(5000), false);
        let (mut old_imgs, mut old_files) = (Vec::new(), Vec::new());
        extract_generated_links(
            "[说明.md](说明.md) ![chart](chart.png)",
            Some(&dir),
            old_scope,
            &mut old_imgs,
            &mut old_files,
        );
        assert!(old_imgs.is_empty());
        assert!(old_files.is_empty());

        // 4. Remote candidate extraction & mtime line parsing.
        let mut remote_candidates = Vec::new();
        super::extract_remote_link_candidates(
            "Generated [report.md](docs/report.md), [line](src/a.rs:10), and ![plot](plot.png)",
            Some(std::path::Path::new("/remote/ws")),
            &mut remote_candidates,
        );
        assert_eq!(
            remote_candidates,
            vec![
                std::path::PathBuf::from("/remote/ws/docs/report.md"),
                std::path::PathBuf::from("/remote/ws/plot.png"),
            ]
        );
        assert_eq!(
            super::parse_mtime_lines("1700000123\n\nnot-a-num\n", 4),
            vec![Some(1700000123), None, None, None]
        );

        // 5. Code files (.rs, .ts, .py) are excluded from written-file cards and link extraction.
        let code_file = dir.join("computer.rs");
        std::fs::write(&code_file, "fn main() {}\n").unwrap();
        let edit_code = ChatItem::Tool {
            id: "5".into(),
            title: "Edit".into(),
            detail: Some("computer.rs".into()),
            path: Some(code_file.clone()),
            output: None,
            status: ToolStatus::Done,
            code: None,
            images: Vec::new(),
        };
        let edit_doc = ChatItem::Tool {
            id: "6".into(),
            title: "Write".into(),
            detail: Some("说明.md".into()),
            path: Some(doc.clone()),
            output: None,
            status: ToolStatus::Done,
            code: None,
            images: Vec::new(),
        };
        let mut written = Vec::new();
        super::collect_written_file_from_item(&edit_code, Some(&dir), false, &mut written);
        super::collect_written_file_from_item(&edit_doc, Some(&dir), false, &mut written);
        assert_eq!(written, vec![doc.clone()]);

        let (mut code_imgs, mut code_files) = (Vec::new(), Vec::new());
        extract_generated_links(
            "Updated [computer.rs](computer.rs) and [说明.md](说明.md)",
            Some(&dir),
            gen_scope,
            &mut code_imgs,
            &mut code_files,
        );
        assert!(code_imgs.is_empty());
        assert_eq!(code_files, vec![doc.clone()]);

        let mut remote_code = Vec::new();
        super::extract_remote_link_candidates(
            "Changed [daemon.rs](src/daemon.rs) and [deck.ppt](out/deck.ppt)",
            Some(std::path::Path::new("/remote/ws")),
            &mut remote_code,
        );
        assert_eq!(remote_code, vec![std::path::PathBuf::from("/remote/ws/out/deck.ppt")]);

        // 6. Remote Windows absolute deliverable paths are not re-joined onto the workspace.
        let win_edit = ChatItem::Tool {
            id: "7".into(),
            title: "Write".into(),
            detail: Some(r"D:\code\demo\index.html".into()),
            path: Some(std::path::PathBuf::from(r"D:\code\demo\index.html")),
            output: None,
            status: ToolStatus::Done,
            code: None,
            images: Vec::new(),
        };
        let win_edit_rel = ChatItem::Tool {
            id: "8".into(),
            title: "Edit".into(),
            detail: Some("sub/report.md".into()),
            path: None,
            output: None,
            status: ToolStatus::Done,
            code: None,
            images: Vec::new(),
        };
        let mut win_written = Vec::new();
        super::collect_written_file_from_item(
            &win_edit,
            Some(std::path::Path::new(r"D:\code\demo")),
            true,
            &mut win_written,
        );
        super::collect_written_file_from_item(
            &win_edit_rel,
            Some(std::path::Path::new(r"D:\code\demo")),
            true,
            &mut win_written,
        );
        assert_eq!(
            win_written,
            vec![
                std::path::PathBuf::from(r"D:\code\demo\index.html"),
                std::path::PathBuf::from(r"D:\code\demo\sub\report.md"),
            ]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_file_summary_computes_common_directory_and_subtitle() {
        use super::{common_parent_dir, directory_card_subtitle};
        use std::path::{Path, PathBuf};

        let ws = Path::new("/Users/dev/project");
        let same_dir = vec![
            PathBuf::from("/Users/dev/project/docs/a.md"),
            PathBuf::from("/Users/dev/project/docs/b.html"),
            PathBuf::from("/Users/dev/project/docs/c.pdf"),
        ];
        let common = common_parent_dir(&same_dir, Some(ws));
        assert_eq!(common, PathBuf::from("/Users/dev/project/docs"));
        assert_eq!(directory_card_subtitle(&common, Some(ws), true), "docs");

        let nested = vec![
            PathBuf::from("/Users/dev/project/out/slides/a.pptx"),
            PathBuf::from("/Users/dev/project/out/reports/b.html"),
            PathBuf::from("/Users/dev/project/out/c.md"),
        ];
        let common_nested = common_parent_dir(&nested, Some(ws));
        assert_eq!(common_nested, PathBuf::from("/Users/dev/project/out"));
        assert_eq!(directory_card_subtitle(&common_nested, Some(ws), true), "out");

        let root_spread = vec![
            PathBuf::from("/Users/dev/project/a.md"),
            PathBuf::from("/Users/dev/project/docs/b.md"),
            PathBuf::from("/Users/dev/project/slides/c.pptx"),
        ];
        let common_root = common_parent_dir(&root_spread, Some(ws));
        assert_eq!(common_root, PathBuf::from("/Users/dev/project"));
        assert_eq!(directory_card_subtitle(&common_root, Some(ws), true), "project");

        // Disjoint roots fall back to workspace instead of filesystem root "/".
        let disjoint = vec![
            PathBuf::from("/tmp/a.md"),
            PathBuf::from("/var/b.html"),
            PathBuf::from("/opt/c.pdf"),
        ];
        assert_eq!(common_parent_dir(&disjoint, Some(ws)), PathBuf::from("/Users/dev/project"));
    }
}

/// Keep only files from a list of dropped paths (directories are not attachable).
fn droppable_attachment_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths.iter().filter(|path| path.is_file()).cloned().collect()
}

/// Whether a drop payload contains at least one attachable file.
fn can_drop_composer_attachment(drag: &dyn std::any::Any) -> bool {
    drag.is::<DraggedFile>()
        || drag
            .downcast_ref::<ExternalPaths>()
            .is_some_and(|paths| paths.paths().iter().any(|path| path.is_file()))
}

/// Keep unique directories from a list of externally dropped paths, in drop order.
fn droppable_project_dirs(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for path in paths {
        if path.is_dir() && !dirs.contains(path) {
            dirs.push(path.clone());
        }
    }
    dirs
}

/// Whether an external drop payload contains at least one directory that can become a project.
fn can_drop_project_folder(drag: &dyn std::any::Any) -> bool {
    drag.downcast_ref::<ExternalPaths>()
        .is_some_and(|paths| paths.paths().iter().any(|path| path.is_dir()))
}

/// Decide whether the bot composer stays in its single-line pill or expands
/// into a multi-line card with the toolbar underneath.
fn next_bot_composer_expanded(
    currently_expanded: bool,
    text: &str,
    has_attachments: bool,
    wrap_rows: usize,
    fits_single_line: bool,
) -> bool {
    if has_attachments || text.contains('\n') || wrap_rows > 1 {
        return true;
    }
    if text.is_empty() {
        return false;
    }
    if currently_expanded {
        !fits_single_line
    } else {
        false
    }
}

/// Spinner plus "Working", in place of a running thread's timestamp.
/// Where a thread stands, as its sidebar dot shows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ThreadStatus {
    /// The agent is working: green, pulsing.
    Working,
    /// The agent waits on an approval: amber.
    NeedsYou,
    /// The last turn ended in an error: red.
    Failed,
    /// A turn finished while the thread was not shown: blue.
    Done,
    /// Nothing new: grey.
    Idle,
}


fn render_status_dot(status: ThreadStatus, id: u64, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let color = match status {
        ThreadStatus::Working => theme.success,
        ThreadStatus::NeedsYou => theme.warning,
        ThreadStatus::Failed => theme.danger,
        ThreadStatus::Done => theme.primary,
        ThreadStatus::Idle => theme.muted_foreground.opacity(0.35),
    };
    let dot = div()
        .id(("thread-status", id))
        .size(px(7.))
        .rounded_full()
        .bg(color);
    if status == ThreadStatus::Working {
        dot.with_animation(
            ("thread-status-pulse", id),
            Animation::new(std::time::Duration::from_millis(1200)).repeat().with_easing(pulsating_between(0.35, 1.)),
            |dot, delta| dot.opacity(delta),
        )
        .into_any_element()
    } else {
        dot.into_any_element()
    }
}

/// A worktree as a picker shows it: its branch, without CodeAny's prefix.
fn worktree_label(worktree: &Worktree) -> String {
    worktree.branch.strip_prefix("codeany/").unwrap_or(&worktree.branch).to_string()
}

/// An answer without the control lines some agents print as text, such as
/// `[MODE_UPDATE] yolo` when their approval mode changes, keeping `<bubble/>`
/// markers intact for multi-bubble bot message rendering.
fn without_control_lines_for_bubbles(text: &str) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    let mut text = Cow::Borrowed(text);
    if text.contains(crate::bots::REMEMBER_OPEN) || text.contains(crate::bots::REMEMBER_ME_OPEN) {
        text = Cow::Owned(crate::bots::take_memories(&text).0);
    }
    if text.contains(crate::bots::NEW_TOPIC) {
        text = Cow::Owned(crate::bots::take_new_topic(&text).0);
    }
    if text.as_bytes().windows(9).any(|w| w.eq_ignore_ascii_case(b"<agc-plan")) {
        text = Cow::Owned(agc_core::strip_plan_tags(&text));
    }
    const MARKERS: [&str; 1] = ["[MODE_UPDATE]"];
    let is_control = |line: &str| MARKERS.iter().any(|m| line.trim_start().starts_with(m));
    if !text.lines().any(is_control) {
        return text;
    }
    text.lines().filter(|line| !is_control(line)).collect::<Vec<_>>().join("\n").into()
}

/// An answer without any control tags or lines (including `<bubble/>`), for
/// plain Markdown views, copy-to-clipboard and sidebar previews.
fn without_control_lines(text: &str) -> std::borrow::Cow<'_, str> {
    let text = without_control_lines_for_bubbles(text);
    if text.contains(crate::bots::BUBBLE_SPLIT) {
        std::borrow::Cow::Owned(crate::bots::strip_bubble_tags(&text))
    } else {
        text
    }
}

/// The first paragraph of a Markdown answer, as written, up to a length a
/// preview shows; `None` for an answer with no text.
fn first_paragraph(text: &str) -> Option<String> {
    let paragraph = text
        .split("\n\n")
        .map(str::trim)
        .find(|p| !p.is_empty())?;
    Some(match paragraph.char_indices().nth(400) {
        Some((cut, _)) => format!("{}…", &paragraph[..cut]),
        None => paragraph.to_string(),
    })
}

/// In place of a thread's time while a background task of its agent runs
/// and no turn does.
fn render_background(cx: &App) -> AnyElement {
    let theme = cx.theme();
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(layout::SPACE_1)
        .text_size(TEXT)
        .text_color(theme.muted_foreground)
        .child(Icon::new(IconName::SquareTerminal).size(ICON))
        .child(t("Background"))
        .into_any_element()
}

/// How long, as "1h 2m", "3m 4s" or "5s".
fn format_span(ms: u64) -> String {
    let secs = ms / 1000;
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

fn render_working(cx: &App) -> AnyElement {
    let theme = cx.theme();
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(layout::SPACE_1)
        .text_size(TEXT)
        .text_color(theme.primary)
        .child(Spinner::new().with_size(crate::style::size::icon_pixels(cx)).color(theme.primary))
        .child(t("Working"))
        .into_any_element()
}

/// A thread's menu: its row's right-click, and the "…" its row shows on hover.
/// What a right click on a project offers.
fn project_menu(
    panel: WeakEntity<AgentPanel>,
    project: PathBuf,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, _| {
        let (new_thread, editor, rename, remove) = (panel.clone(), panel.clone(), panel.clone(), panel.clone());
        let (thread_in, opened, renamed, removed) = (project.clone(), project.clone(), project.clone(), project.clone());
        menu.item(crate::style::menu_item(t("New Thread")).on_click(move |_, window, cx| {
            new_thread.update(cx, |this, cx| this.new_thread_in_project(Some(thread_in.clone()), window, cx)).ok();
        }))
        .item(crate::style::menu_item(t("Open in Editor")).on_click(move |_, _, cx| {
            editor.update(cx, |this, cx| cx.emit(AgentPanelEvent::OpenProjectInEditor {
                machine: this.machine.clone(),
                project: opened.clone(),
            })).ok();
        }))
        .item(crate::style::menu_item(t("Edit")).on_click(move |_, window, cx| {
            rename.update(cx, |this, cx| this.open_project_dialog(Some(renamed.clone()), window, cx)).ok();
        }))
        .separator()
        .item(crate::style::menu_item(t("Remove Project…")).on_click(move |_, window, cx| {
            remove.update(cx, |this, cx| this.confirm_remove_project(removed.clone(), window, cx)).ok();
        }))
    }
}

fn no_project_menu(
    panel: WeakEntity<AgentPanel>,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, _| {
        let new_thread = panel.clone();
        menu.item(crate::style::menu_item(t("New Thread")).on_click(move |_, window, cx| {
            new_thread.update(cx, |this, cx| this.new_thread_in_project(None, window, cx)).ok();
        }))
    }
}

fn thread_menu(
    panel: WeakEntity<AgentPanel>,
    id: u64,
    settled: bool,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, _| {
        let (settle, delete) = (panel.clone(), panel.clone());
        menu.item(
            crate::style::menu_item(t(if settled { "Unarchive" } else { "Archive" })).on_click(move |_, _, cx| {
                settle.update(cx, |this, cx| this.set_settled(id, !settled, cx)).ok();
            }),
        )
        .separator()
        .item(crate::style::menu_item(t("Delete…")).on_click(move |_, window, cx| {
            delete.update(cx, |this, cx| this.confirm_delete(id, window, cx)).ok();
        }))
    }
}

/// An attached file that is not an image: its icon and name.
fn file_label(path: &std::path::Path, theme: &gpui_kit::component::Theme) -> Div {
    let name = attachment_name(path);
    div()
        .h_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(layout::SPACE_2)
        .text_size(TEXT)
        .text_color(theme.foreground)
        .child(Icon::new(IconName::FileText).size(ICON).flex_none().text_color(theme.muted_foreground))
        .child(div().min_w_0().overflow_hidden().text_ellipsis().whitespace_nowrap().child(name))
}

/// A file's name, short: a name that holds a path (a `:` in it is a `/` in
/// Finder, "/Users/…/BIR_FORM_USA.docx") shows its last part, and a long one
/// is shortened in the middle so its end and extension still show.
fn attachment_name(path: &std::path::Path) -> String {
    const HEAD: usize = 8;
    const TAIL: usize = 18;
    let full = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = full.rsplit(':').find(|part| !part.is_empty()).unwrap_or(&full).to_string();
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= HEAD + TAIL + 1 {
        return name;
    }
    let head: String = chars[..HEAD].iter().collect();
    let tail: String = chars[chars.len() - TAIL..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod connector_card_tests {
    use codeany_core::turn_cards::{
        AutomationSetupCard, ConnectorCardStatus, extract_automation_setup_cards,
        extract_connector_cards,
    };
    use crate::threads::{ChatItem, ToolStatus};

    #[test]
    fn extracts_connect_card_and_updates_status_from_wait_output() {
        let items = vec![
            ChatItem::Tool {
                id: "1".into(),
                title: "connect_connector".into(),
                detail: None,
                path: None,
                output: Some(
                    serde_json::json!({
                        "session_id": "sess_gmail_1",
                        "connector": "gmail",
                        "title": "Gmail",
                        "avatar_url": "https://api.connany.com/connectors/gmail/avatar.svg",
                        "connect_url": "https://api.connany.com/connect/tok_abc"
                    })
                    .to_string(),
                ),
                status: ToolStatus::Done,
                code: None,
                images: Vec::new(),
            },
            ChatItem::Tool {
                id: "2".into(),
                title: "wait_for_connector".into(),
                detail: None,
                path: None,
                output: Some(
                    serde_json::json!({
                        "status": "connected",
                        "connector": "gmail",
                        "connection": { "id": "conn_1", "account": "alice@gmail.com" }
                    })
                    .to_string(),
                ),
                status: ToolStatus::Done,
                code: None,
                images: Vec::new(),
            },
        ];
        let cards = extract_connector_cards(&items, &[0, 1]);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].title, "Gmail");
        assert_eq!(cards[0].connect_url, "https://api.connany.com/connect/tok_abc");
        assert_eq!(
            cards[0].tool_status,
            Some(ConnectorCardStatus::Connected {
                account: Some("alice@gmail.com".into()),
                add_url: None,
            })
        );
    }

    #[test]
    fn extracts_automation_permission_and_setup_cards() {
        let items = vec![
            ChatItem::Tool {
                id: "t1".into(),
                title: "Computer".into(),
                detail: Some("permissions".into()),
                path: None,
                output: Some(
                    serde_json::json!({
                        "supported": true,
                        "enabled": true,
                        "accessibility": false,
                        "screen_recording": false
                    })
                    .to_string(),
                ),
                status: ToolStatus::Done,
                code: None,
                images: Vec::new(),
            },
            ChatItem::Tool {
                id: "t2".into(),
                title: "Browser".into(),
                detail: Some("open".into()),
                path: None,
                output: Some("extension_not_connected: CodeAny Browser Extension is not connected".into()),
                status: ToolStatus::Failed,
                code: None,
                images: Vec::new(),
            },
        ];
        let cards = extract_automation_setup_cards(&items, &[0, 1]);
        assert_eq!(
            cards,
            vec![
                AutomationSetupCard::MacOsPermissions {
                    missing_accessibility: true,
                    missing_screen_recording: true,
                },
                AutomationSetupCard::BrowserSetupRequired {
                    extension_connected: false,
                },
            ]
        );

        // When Headless Browser is enabled and Chromium is available, browser status
        // must NOT show the Browser Setup card.
        let headless_ready = vec![ChatItem::Tool {
            id: "t3".into(),
            title: "Browser".into(),
            detail: Some("status".into()),
            path: None,
            output: Some(
                serde_json::json!({
                    "enabled": false,
                    "headless_enabled": true,
                    "extension_connected": false,
                    "default_mode": "headless",
                    "headless_available": true,
                    "is_server_mode": false
                })
                .to_string(),
            ),
            status: ToolStatus::Done,
            code: None,
            images: Vec::new(),
        }];
        assert!(extract_automation_setup_cards(&headless_ready, &[0]).is_empty());

        // When neither Extension Browser Use nor Headless Browser is enabled,
        // browser status surfaces the Browser Setup card.
        let both_disabled = vec![ChatItem::Tool {
            id: "t4".into(),
            title: "Browser".into(),
            detail: Some("status".into()),
            path: None,
            output: Some(
                serde_json::json!({
                    "enabled": false,
                    "headless_enabled": false,
                    "extension_connected": false,
                    "default_mode": "not_installed",
                    "headless_available": true,
                    "is_server_mode": false
                })
                .to_string(),
            ),
            status: ToolStatus::Done,
            code: None,
            images: Vec::new(),
        }];
        assert_eq!(
            extract_automation_setup_cards(&both_disabled, &[0]),
            vec![AutomationSetupCard::BrowserSetupRequired {
                extension_connected: false,
            }]
        );
    }

    #[test]
    fn interrupted_errors_are_detected() {
        assert!(super::is_interrupted_error("Interrupted"));
        assert!(super::is_interrupted_error("  Interrupted\n"));
        assert!(!super::is_interrupted_error("The turn failed"));
        assert!(!super::is_interrupted_error("rate limit exceeded"));
    }
}
