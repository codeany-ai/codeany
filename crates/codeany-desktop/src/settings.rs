//! The settings window: a modal with sections on the left, like Termany's.

use crate::style::AppButtonStyle as _;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    Disableable as _,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    menu::DropdownMenu as _,
    switch::Switch,
    window_paddings,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::json;

use crate::desktop_devices::{self, call as device_call};

use crate::{
    agent_icons::agent_icon,
    keymap,
    agent_panel::AgentPanel,
    peer, remote, style,
    themes::{self, Palette, THEMES},
};
use crate::style::size::{TEXT, ICON};
use crate::i18n::{t, tf};

#[path = "settings_tasks.rs"]
mod tasks_pane;
#[path = "settings_ssh.rs"]
mod ssh_pane;
#[path = "settings_script.rs"]
mod script_pane;
#[path = "settings_workspaces.rs"]
mod workspaces_pane;
#[path = "settings_integrations.rs"]
mod integrations_pane;
#[path = "settings_im_channels.rs"]
mod im_channels_pane;
#[path = "settings_automation.rs"]
mod automation_pane;

pub(crate) use integrations_pane::render_connector_avatar;

/// The dialog's size; the content scrolls inside.
pub const WIDTH: f32 = 1040.;
pub const HEIGHT: f32 = 720.;
const FRAME_BORDER: Pixels = px(1.);
const NAV_WIDTH: f32 = 220.;
const CONTENT_PADDING: Pixels = px(28.);
const CARD_PADDING: Rems = rems(1.);
const REPO: &str = "https://github.com/thinkany-ai/codeany";
/// About-section destinations, like Termany's.
const ABOUT_LINKS: &[(&str, &str)] = &[
    ("Website", "https://codeany.ai?utm_source=codeany_app&utm_medium=settings_about"),
    ("Source code", REPO),
    ("Feedback", "https://github.com/thinkany-ai/codeany/issues"),
];
const THEME_CARD_MIN_WIDTH: Pixels = px(188.);
const CARD_BORDER: Pixels = px(2.);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    General,
    Appearance,
    Integrations,
    Automation,
    Agents,
    Tasks,
    Devices,
    CloudAccount,
    Workspaces,
    Shortcuts,
    About,
    Products,
}

/// The tabs of Settings → Devices.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceTab {
    /// This machine's account and sharing settings, authorization code, and
    /// other devices connected by account or authorization code.
    Account,
    /// Servers reached over SSH.
    Ssh,
    /// Servers installed and connected via script or agent skill.
    Script,
}

impl DeviceTab {
    const ALL: [DeviceTab; 3] = [DeviceTab::Account, DeviceTab::Ssh, DeviceTab::Script];

    fn label(self) -> &'static str {
        match self {
            DeviceTab::Account => "Account connection",
            DeviceTab::Ssh => "SSH connection",
            DeviceTab::Script => "Script connection",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AgentTab {
    Installed,
    NotInstalled,
}

impl AgentTab {
    const ALL: [AgentTab; 2] = [AgentTab::Installed, AgentTab::NotInstalled];

    fn label(self) -> &'static str {
        match self {
            AgentTab::Installed => "Installed",
            AgentTab::NotInstalled => "Not installed",
        }
    }
}

/// Which section's device picker: each keeps the device it shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceFilter {
    Agents,
    Tasks,
    Workspaces,
    Integrations,
    Automation,
}

impl Section {
    /// The sidebar's groups: the app itself, then what spans devices.
    const GROUPS: [(Option<&'static str>, &'static [Section]); 2] = [
        (
            None,
            &[
                Section::General,
                Section::Appearance,
                Section::Shortcuts,
                Section::About,
                Section::Products,
            ],
        ),
        (
            Some("Multi-device sync"),
            &[
                Section::CloudAccount,
                Section::Devices,
                Section::Workspaces,
                Section::Agents,
                Section::Tasks,
                Section::Automation,
                Section::Integrations,
            ],
        ),
    ];

    fn label(self) -> &'static str {
        match self {
            Section::General => "General",
            Section::Appearance => "Appearance",
            Section::Integrations => "Integrations",
            Section::Automation => "Automation",
            Section::Agents => "Agents",
            Section::Tasks => "Scheduled tasks",
            Section::Devices => "Devices",
            Section::CloudAccount => "Cloud account",
            Section::Workspaces => "Workspaces",
            Section::Shortcuts => "Shortcuts",
            Section::About => "About",
            Section::Products => "More from Us",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Section::General => IconName::Settings,
            Section::Appearance => IconName::Palette,
            Section::Integrations => IconName::Wrench,
            Section::Automation => IconName::Globe,
            Section::Agents => IconName::Bot,
            Section::Tasks => IconName::CalendarClock,
            Section::Devices => IconName::Monitor,
            Section::CloudAccount => IconName::User,
            Section::Workspaces => IconName::Layers,
            Section::Shortcuts => IconName::Keyboard,
            Section::About => IconName::Info,
            Section::Products => IconName::LayoutGrid,
        }
    }
}

/// The agent settings being edited.
struct AgentEditor {
    device: Option<String>,
    id: String,
    source: Option<String>,
    new_protocol: Option<agl::agents::Protocol>,
    name: Entity<InputState>,
    original_name: String,
    path: Entity<InputState>,
    args: Entity<TextareaState>,
    /// `NAME=value` per line, set on the agent's processes.
    env: Entity<TextareaState>,
    /// The executable when the editor opened, to tell whether it changed.
    original_command: String,
    /// Whether that executable was chosen here, not found on the PATH.
    custom_command: bool,
    original_env: Vec<(String, String)>,
    original_args: Vec<String>,
    editable: bool,
    builtin: bool,
    loading: bool,
    icon: IconChoice,
    error: Option<String>,
    saving: bool,
    confirm_delete: bool,
}

impl AgentEditor {
    fn is_draft(&self) -> bool {
        self.source.is_some() || self.new_protocol.is_some()
    }
}

enum IconChoice {
    Keep,
    Picked(PathBuf),
    /// Back to the agent's own logo.
    Reset,
}

#[derive(Clone)]
enum AgentTest {
    Running,
    Passed(std::time::Duration),
    Failed(String),
}

/// Whether devices can join through a codeany.ai account. Without it
/// devices connect with an authorization code only; a machine already
/// signed in still shows the account and can sign out.
const ACCOUNTS: bool = true;

/// Shortcuts that belong to one control and cannot be changed.
const FIXED_SHORTCUTS: &[(&str, &str)] = &[
    ("↩", "Send message"),
    ("⇧↩", "New line in message"),
    ("⌘1 … ⌘9", "Pick a model"),
];

fn logo() -> Arc<Image> {
    static LOGO: OnceLock<Arc<Image>> = OnceLock::new();
    LOGO.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../../../assets/codeany.png").to_vec(),
        ))
    })
    .clone()
}

/// What a command run from the Agents page does to an agent's CLI.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AgentOperationKind {
    Install,
    Update,
    Uninstall,
}

/// An install, update or uninstall command from agl, running in a terminal
/// under the agent's row.
struct AgentOperation {
    device: Option<String>,
    agent: String,
    kind: AgentOperationKind,
    command: String,
    terminal: Result<Entity<crate::terminal::TerminalView>, String>,
    tab: Option<WeakEntity<crate::surfaces::TerminalSurface>>,
    finished: bool,
    /// The command ended with an error (or its status is unknown).
    failed: bool,
    _exit: Option<Subscription>,
    _open_url: Option<Subscription>,
}

/// Looking up the agents' newest published versions.
enum AgentUpdates {
    Unchecked,
    Checking,
    Checked(HashMap<String, crate::agl_bridge::AgentUpdate>),
}

pub struct Settings {
    section: Section,
    agent_panel: WeakEntity<AgentPanel>,
    port_input: Option<Entity<InputState>>,
    port_saved: bool,
    port_error: Option<String>,
    autostart: Option<Result<bool, String>>,
    autostart_error: Option<String>,
    /// Every device, while Devices is shown.
    devices: Option<Result<Vec<remote::Device>, String>>,
    loading_devices: bool,
    device_state: Option<desktop_devices::State>,
    /// A sign-in, sign-out or other device action is under way.
    busy: bool,
    /// The last device action's failure.
    device_error: Option<String>,
    name_input: Option<Entity<InputState>>,
    /// The authorization code pasted to connect a device.
    auth_input: Option<Entity<InputState>>,
    /// The SSH server being added or changed, with its inputs.
    ssh_form: Option<ssh_pane::SshForm>,
    /// Why a server could not be removed.
    ssh_error: Option<String>,
    script_platform: crate::script_connect::Platform,
    script_copy: Option<script_pane::CopyState>,
    /// Enter in each input does what its button does.
    _input_subscriptions: Vec<Subscription>,
    /// The device being renamed.
    renaming: Option<String>,
    /// An action waiting for a second click.
    confirm: Option<Confirm>,
    /// Connecting or verifying a device.
    link: Option<Link>,
    /// The authorization code was just copied.
    copied: bool,
    /// Latest published server release version, for offering remote server updates.
    latest_server_version: Option<String>,
    /// In-progress or recent remote self-update state per device id.
    remote_updates: HashMap<String, RemoteUpdateState>,
    /// The agent whose settings are open, with its inputs.
    agent_editor: Option<AgentEditor>,
    /// Connection tests, by agent: running, or how the last one went.
    agent_tests: HashMap<String, AgentTest>,
    /// The install, update or uninstall under way or just finished.
    agent_operation: Option<AgentOperation>,
    agent_device: Option<String>,
    /// The device whose scheduled tasks show; None is this one.
    task_device: Option<String>,
    /// The device whose workspaces show; None is this one.
    workspace_device: Option<String>,
    /// The device whose integrations show; None is this one.
    integration_device: Option<String>,
    /// The device whose Browser & Computer settings show; None is this one.
    automation_device: Option<String>,
    /// The tab Settings → Devices shows.
    device_tab: DeviceTab,
    /// The tab Settings → Agents shows (Installed / Not installed).
    agent_tab: AgentTab,
    /// The workspace being made or changed.
    workspace_editor: Option<workspaces_pane::WorkspaceEditor>,
    /// The workspace waiting for its deletion to be confirmed.
    workspace_delete: Option<String>,
    /// Why a workspace could not be deleted.
    workspace_error: Option<String>,
    /// Newer versions found for this machine's agents.
    agent_updates: AgentUpdates,
    /// The agent whose uninstall waits for a second click.
    agent_uninstall: Option<String>,
    /// The scheduled task being made or changed, with its inputs.
    task_editor: Option<tasks_pane::TaskEditor>,
    /// The task waiting for its deletion to be confirmed.
    task_delete: Option<String>,
    /// Why a task could not be started on.
    task_error: Option<String>,
    /// Measuring every way to every device.
    measuring: bool,
    _devices_poll: Option<Task<()>>,
    _link_poll: Option<Task<()>>,
    /// Re-render About when an update turns up.
    _update_watch: Option<Subscription>,
    /// Re-render About when a deferred background-service upgrade changes state.
    _service_upgrade_watch: Option<Subscription>,
    /// Redraws About as a Windows or Linux update progresses.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    _update_activity_watch: Option<Subscription>,
    /// The shortcut waiting for its new keystroke.
    recording: Option<&'static str>,
    _recorder: Option<Subscription>,
    products: Vec<crate::products::Product>,
    product_icons: HashMap<String, PathBuf>,
    products_loaded: bool,
    connany: integrations_pane::ConnanyState,
    fastclaw: integrations_pane::CloudAgentState,
    grok_bot: integrations_pane::GrokBotState,
    imc: im_channels_pane::ImChannelsState,
    automation: automation_pane::AutomationState,
}

#[derive(Clone, PartialEq, Eq)]
enum RemoteUpdateState {
    Updating,
    Restarting(String),
    Scheduled(String),
    Failed(String),
}

#[derive(Clone, PartialEq, Eq)]
enum Confirm {
    SignOut,
    /// Unpair the device with this public key.
    Unpair(String),
    /// Remove a device from the account.
    Revoke(String),
    /// Delete the SSH server with this id.
    RemoveSsh(String),
}

enum Link {
    /// On the device that connects: paste the other's authorization code,
    /// then wait until someone there accepts the request.
    Connect {
        contacting: bool,
        offer: Option<peer::Offer>,
        connected: bool,
        error: Option<String>,
    },
}

impl Settings {
    pub fn new(agent_panel: &Entity<AgentPanel>, cx: &mut Context<Self>) -> Self {
        cx.observe(agent_panel, |_, _, cx| cx.notify()).detach();
        let products = crate::products::load_cached_or_builtin();
        let product_icons = crate::products::cached_icons(&products);
        Self {
            section: Section::Appearance,
            agent_panel: agent_panel.downgrade(),
            port_input: None,
            port_saved: false,
            port_error: None,
            autostart: None,
            autostart_error: None,
            devices: None,
            loading_devices: false,
            device_state: None,
            busy: false,
            device_error: None,
            name_input: None,
            auth_input: None,
            ssh_form: None,
            ssh_error: None,
            script_platform: crate::script_connect::Platform::Unix,
            script_copy: None,
            latest_server_version: None,
            remote_updates: HashMap::new(),
            _input_subscriptions: Vec::new(),
            agent_editor: None,
            agent_tests: HashMap::new(),
            agent_operation: None,
            agent_device: None,
            task_device: None,
            workspace_device: None,
            integration_device: None,
            automation_device: None,
            device_tab: DeviceTab::Account,
            agent_tab: AgentTab::Installed,
            workspace_editor: None,
            workspace_delete: None,
            workspace_error: None,
            agent_updates: AgentUpdates::Unchecked,
            agent_uninstall: None,
            task_editor: None,
            task_delete: None,
            task_error: None,
            renaming: None,
            confirm: None,
            link: None,
            copied: false,
            measuring: false,
            _devices_poll: None,
            _link_poll: None,
            _update_watch: None,
            _service_upgrade_watch: None,
            _update_activity_watch: None,
            recording: None,
            _recorder: None,
            products,
            product_icons,
            products_loaded: false,
            connany: integrations_pane::ConnanyState::default(),
            fastclaw: integrations_pane::CloudAgentState::default(),
            grok_bot: integrations_pane::GrokBotState::default(),
            imc: im_channels_pane::ImChannelsState::default(),
            automation: automation_pane::AutomationState::default(),
        }
    }

    pub(crate) fn show_appearance(&mut self, cx: &mut Context<Self>) {
        self.section = Section::Appearance;
        cx.notify();
    }

    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let inner_radius = (theme.radius_lg - FRAME_BORDER).max(px(0.));
        div()
            .w(px(NAV_WIDTH))
            .flex_none()
            .h_full()
            .px_4()
            .py_6()
            .flex()
            .flex_col()
            .gap_1()
            // Overflow clips to a rectangle, so the sidebar paints its own
            // left corners inside the dialog border.
            .rounded_tl(inner_radius)
            .rounded_bl(inner_radius)
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(
                div()
                    .px_2()
                    .pb_3()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Settings")),
            )
            .children(Section::GROUPS.into_iter().enumerate().flat_map(|(ix, (title, sections))| {
                let heading = title.map(|title| {
                    div()
                        .px_2()
                        .when(ix > 0, |this| this.pt_5())
                        .pb_2()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(t(title))
                        .into_any_element()
                });
                let items = sections.iter().map(|&section| self.render_nav_item(section, cx).into_any_element()).collect::<Vec<_>>();
                heading.into_iter().chain(items)
            }))
    }

    fn render_nav_item(&self, section: Section, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let selected = self.section == section;
        div()
            .id(section.label())
            .h(px(36.))
            .px_2()
            .flex()
            .items_center()
            .gap(px(10.))
            .rounded_lg()
            .text_size(TEXT)
            .cursor_pointer()
            .when(selected, |this| this.bg(theme.list_active))
            .when(!selected, |this| this.hover(|this| this.bg(theme.list_hover)))
            .child(
                Icon::new(section.icon())
                    .size(ICON)
                    .text_color(if selected { theme.primary } else { theme.muted_foreground }),
            )
            .child(t(section.label()))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_section(section, cx);
            }))
    }

    pub(crate) fn show_agents_for(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
        if self.agent_device != machine {
            self.agent_device = machine;
            self.reset_agent_state();
        }
        self.select_section(Section::Agents, cx);
    }

    pub(crate) fn show_workspaces(&mut self, cx: &mut Context<Self>) {
        self.select_section(Section::Workspaces, cx);
    }

    pub(crate) fn show_cloud_agents_for(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
        self.connany.tab = integrations_pane::IntegrationTab::CloudAgents;
        if self.integration_device != machine {
            self.integration_device = machine;
            self.reset_integration_state();
        }
        self.select_section(Section::Integrations, cx);
    }

    pub(crate) fn show_grok_bots(&mut self, cx: &mut Context<Self>) {
        self.connany.tab = integrations_pane::IntegrationTab::GrokBot;
        self.select_section(Section::Integrations, cx);
    }

    pub(crate) fn show_grok_bots_for(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
        self.connany.tab = integrations_pane::IntegrationTab::GrokBot;
        if self.integration_device != machine {
            self.integration_device = machine;
            self.reset_integration_state();
        }
        self.select_section(Section::Integrations, cx);
    }

    pub(crate) fn show_automation(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
        if self.automation_device != machine {
            self.automation_device = machine;
            self.automation.reset_for_device();
        }
        self.select_section(Section::Automation, cx);
    }

    fn reset_agent_state(&mut self) {
        self.agent_editor = None;
        self.agent_tests.clear();
        self.agent_operation = None;
        self.agent_updates = AgentUpdates::Unchecked;
        self.agent_uninstall = None;
    }

    fn reset_integration_state(&mut self) {
        let tab = self.connany.tab;
        self.connany = integrations_pane::ConnanyState {
            tab,
            ..Default::default()
        };
        self.fastclaw.reset_for_device();
        self.grok_bot.reset_for_device();
    }

    pub(crate) fn show_cloud_account(&mut self, cx: &mut Context<Self>) {
        self.select_section(Section::CloudAccount, cx);
    }

    fn select_section(&mut self, section: Section, cx: &mut Context<Self>) {
        self.section = section;
        self.stop_recording(cx);
        if matches!(
            section,
            Section::Devices | Section::CloudAccount | Section::General | Section::Integrations | Section::Automation
        ) {
            self.watch_devices(cx);
        }
        if section == Section::Integrations {
            self.load_connany_overview(cx);
            self.load_fastclaw_overview(cx);
            self.load_grok_bot_overview(cx);
        }
        if section == Section::Automation {
            self.load_automation(cx);
        }
        if section == Section::Products && !self.products_loaded {
            self.products_loaded = true;
            cx.spawn(async move |this, cx| {
                let handle = crate::agl_bridge::runtime().spawn(crate::products::refresh());
                if let Ok((products, icons)) = handle.await {
                    this.update(cx, |this, cx| {
                        this.products = products;
                        this.product_icons = icons;
                        cx.notify();
                    })
                    .ok();
                }
            })
            .detach();
        }
        cx.notify();
    }

    pub(crate) fn reset_device_filters(&mut self, machine: Option<String>, cx: &mut Context<Self>) {
        if self.agent_editor.is_none()
            && self.agent_operation.as_ref().is_none_or(|op| op.finished)
            && self.agent_device != machine
        {
            self.agent_device = machine.clone();
            self.reset_agent_state();
        }
        if self.workspace_editor.is_none() {
            self.workspace_device = machine.clone();
        }
        if self.task_editor.is_none() {
            self.task_device = machine.clone();
        }
        if self.integration_device != machine {
            self.integration_device = machine.clone();
            self.reset_integration_state();
        }
        if self.automation_device != machine {
            self.automation_device = machine;
            self.automation.reset_for_device();
        }
        cx.notify();
    }

    fn device_heading(&self, title: &'static str, filter: DeviceFilter, cx: &Context<Self>) -> Div {
        let selected = match filter {
            DeviceFilter::Agents => self.agent_device.clone(),
            DeviceFilter::Tasks => self.task_device.clone(),
            DeviceFilter::Workspaces => self.workspace_device.clone(),
            DeviceFilter::Integrations => self.integration_device.clone(),
            DeviceFilter::Automation => self.automation_device.clone(),
        };
        // This device goes by its name, tagged as this one in the menu.
        let mut choices = vec![(None, remote::this_name())];
        if let Some(panel) = self.agent_panel.upgrade() {
            let panel = panel.read(cx);
            let mut devices = panel.settings_devices();
            // A device with something of its own here is listed even offline.
            let mut add = |id: String, name: String| {
                if !devices.iter().any(|(device, _)| device == &id) {
                    devices.push((id, name));
                }
            };
            match filter {
                DeviceFilter::Tasks => {
                    for task in panel.tasks() {
                        if let Some(id) = task.context.machine {
                            let name = panel.machine_name(&id, task.context.machine_name.as_deref());
                            add(id, name);
                        }
                    }
                }
                DeviceFilter::Workspaces => {
                    for w in panel.workspaces() {
                        if let Some(id) = w.device {
                            let name = panel.machine_name(&id, w.device_name.as_deref());
                            add(id, name);
                        }
                    }
                }
                DeviceFilter::Agents | DeviceFilter::Integrations | DeviceFilter::Automation => {}
            }
            if let Some(id) = &selected
                && !devices.iter().any(|(device, _)| device == id)
            {
                devices.push((id.clone(), panel.machine_name(id, None)));
            }
            choices.extend(devices.into_iter().map(|(id, name)| (Some(id), name)));
        }
        let label = choices.iter().find(|(choice, _)| choice == &selected)
            .map(|(_, label)| label.clone()).unwrap_or_else(|| t("Device").into());
        let settings = cx.entity().downgrade();
        // The picker goes under the title: on the right it would sit
        // against the window's close button.
        div().flex().flex_col().items_start().gap_3().mb_3()
            .child(div().text_size(TEXT).font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground).child(t(title)))
            .child(Button::new(match filter {
                    DeviceFilter::Agents => "agent-device-filter",
                    DeviceFilter::Tasks => "task-device-filter",
                    DeviceFilter::Workspaces => "workspace-device-filter",
                    DeviceFilter::Integrations => "integration-device-filter",
                    DeviceFilter::Automation => "automation-device-filter",
                })
                .outline().app_icon(IconName::Monitor).app_label(label).dropdown_caret(true)
                .disabled(match filter {
                    DeviceFilter::Tasks => self.task_editor.is_some(),
                    DeviceFilter::Workspaces => self.workspace_editor.is_some(),
                    DeviceFilter::Agents => {
                        self.agent_editor.is_some()
                            || self.agent_operation.as_ref().is_some_and(|op| !op.finished)
                    }
                    DeviceFilter::Integrations => {
                        self.fastclaw.saving
                            || self.grok_bot.saving
                            || self.connany.connecting.is_some()
                    }
                    DeviceFilter::Automation => self.automation.busy,
                })
                .dropdown_menu(move |menu, _, _| {
                    choices.iter().fold(menu, |menu, (choice, name)| {
                        let checked = choice == &selected;
                        let choice = choice.clone();
                        let settings = settings.clone();
                        let item = if choice.is_none() {
                            style::menu_item_with_badge(name.clone(), t("This device"))
                        } else {
                            style::menu_item(name.clone())
                        };
                        menu.item(item.checked(checked).on_click(move |_, _, cx| {
                            settings.update(cx, |this, cx| {
                                match filter {
                                    DeviceFilter::Tasks => {
                                        this.task_device = choice.clone();
                                        this.task_delete = None;
                                    }
                                    DeviceFilter::Workspaces => {
                                        this.workspace_device = choice.clone();
                                        this.workspace_delete = None;
                                        this.workspace_error = None;
                                    }
                                    DeviceFilter::Agents => {
                                        if this.agent_device != choice {
                                            this.agent_device = choice.clone();
                                            this.reset_agent_state();
                                        }
                                    }
                                    DeviceFilter::Integrations => {
                                        if this.integration_device != choice {
                                            this.integration_device = choice.clone();
                                            this.on_integration_device_changed(cx);
                                        }
                                    }
                                    DeviceFilter::Automation => {
                                        if this.automation_device != choice {
                                            this.automation_device = choice.clone();
                                            this.automation.reset_for_device();
                                            this.load_automation(cx);
                                        }
                                    }
                                }
                                cx.notify();
                            }).ok();
                        }))
                    })
                }))
    }

    fn heading(title: &'static str, cx: &App) -> impl IntoElement {
        div()
            .mb_4()
            .text_size(TEXT)
            .font_weight(FontWeight::MEDIUM)
            .text_color(cx.theme().muted_foreground)
            .child(t(title))
    }

    /// A labelled setting: name and hint on the left, the control on the right.
    fn row(label: &'static str, hint: Option<String>, control: AnyElement, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .py_3()
            .flex()
            .items_center()
            .gap_4()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().text_size(TEXT).child(t(label)))
                    .when_some(hint, |this, hint| {
                        this.child(
                            div()
                                .text_size(TEXT)
                                .text_color(theme.muted_foreground)
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(hint),
                        )
                    }),
            )
            .child(control)
    }

    fn render_general(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(panel) = self.agent_panel.upgrade() else {
            return div().into_any_element();
        };
        let language = panel.read(cx).language_preference();
        let language_menu = Button::new("language")
            .outline()
            .app_label(match language {
                Some(language) => language.label().to_string(),
                None => format!("{} ({})", crate::i18n::t("System"), crate::i18n::system_language().label()),
            })
            .dropdown_caret(true)
            .dropdown_menu({
                let weak = panel.downgrade();
                move |mut menu, _, _| {
                    let system = weak.clone();
                    menu = menu
                        .item(
                            crate::style::menu_item(format!(
                                "{} ({})",
                                crate::i18n::t("System"),
                                crate::i18n::system_language().label()
                            ))
                            .checked(language.is_none())
                            .on_click(move |_, _, cx| {
                                system.update(cx, |panel, cx| panel.set_language(None, cx)).ok();
                            }),
                        )
                        .separator();
                    for choice in crate::i18n::Language::ALL {
                        let weak = weak.clone();
                        menu = menu.item(
                            crate::style::menu_item(choice.label())
                                .checked(language == Some(choice))
                                .on_click(move |_, _, cx| {
                                    weak.update(cx, |panel, cx| panel.set_language(Some(choice), cx)).ok();
                                }),
                        );
                    }
                    menu
                }
            });
        let sidebar_layout = panel.read(cx).sidebar_layout();
        let sidebar_tabs = panel.read(cx).sidebar_tabs();
        let sidebar_usage = panel.read(cx).sidebar_usage();
        let enabled_count = sidebar_tabs.enabled_count();
        let theme = cx.theme().clone();
        let layout_card = |id: &'static str,
                           label: &'static str,
                           hint: &'static str,
                           choice: crate::threads::SidebarLayout,
                           preview: AnyElement| {
            let selected = sidebar_layout == choice;
            let weak = panel.downgrade();
            let card_radius = theme.radius_lg;
            div()
                .id(id)
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1p5()
                .cursor_pointer()
                .child(
                    div()
                        .h(px(80.))
                        .rounded(card_radius)
                        .overflow_hidden()
                        .border(CARD_BORDER)
                        .border_color(if selected { theme.primary } else { theme.border })
                        .child(preview),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(TEXT)
                        .text_color(if selected { theme.foreground } else { theme.foreground.opacity(0.85) })
                        .child(t(label))
                        .when(selected, |this| {
                            this.child(Icon::new(IconName::Check).size(ICON).text_color(theme.primary))
                        }),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(t(hint)),
                )
                .on_click(cx.listener(move |_, _, _, cx| {
                    weak.update(cx, |panel, cx| panel.set_sidebar_layout(choice, cx)).ok();
                    cx.notify();
                }))
        };
        let line = |w: f32, opacity: f32| {
            div()
                .w(px(w))
                .h(px(4.))
                .rounded_full()
                .bg(theme.foreground.opacity(opacity))
        };
        let content_pane = || {
            div()
                .flex_1()
                .h_full()
                .bg(theme.background)
                .p_2()
                .flex()
                .flex_col()
                .gap_1p5()
                .child(line(42., 0.16))
                .child(line(64., 0.08))
                .child(line(52., 0.08))
        };
        let bottom_preview = div()
            .size_full()
            .flex()
            .child(
                div()
                    .w(px(64.))
                    .h_full()
                    .bg(theme.sidebar)
                    .border_r_1()
                    .border_color(theme.sidebar_border)
                    .p_1p5()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(line(32., 0.22))
                    .child(line(44., 0.12))
                    .child(line(38., 0.12))
                    .child(div().flex_1())
                    .child(
                        div()
                            .h(px(12.))
                            .w_full()
                            .px_1()
                            .rounded_full()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.background.opacity(0.8))
                            .flex()
                            .items_center()
                            .justify_around()
                            .child(div().size(px(5.)).rounded_full().bg(theme.primary))
                            .child(div().size(px(4.)).rounded_full().bg(theme.muted_foreground.opacity(0.5)))
                            .child(div().size(px(4.)).rounded_full().bg(theme.muted_foreground.opacity(0.5))),
                    ),
            )
            .child(content_pane())
            .into_any_element();
        let left_preview = div()
            .size_full()
            .flex()
            .child(
                div()
                    .w(px(18.))
                    .h_full()
                    .bg(theme.sidebar)
                    .border_r_1()
                    .border_color(theme.sidebar_border)
                    .py_1p5()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1()
                    .child(div().size(px(8.)).rounded(px(2.5)).bg(theme.primary))
                    .child(div().size(px(7.)).rounded(px(2.)).bg(theme.muted_foreground.opacity(0.35)))
                    .child(div().size(px(7.)).rounded(px(2.)).bg(theme.muted_foreground.opacity(0.35)))
                    .child(div().flex_1())
                    .child(div().size(px(6.)).rounded(px(2.)).bg(theme.muted_foreground.opacity(0.3))),
            )
            .child(
                div()
                    .w(px(48.))
                    .h_full()
                    .bg(theme.sidebar)
                    .border_r_1()
                    .border_color(theme.sidebar_border)
                    .p_1p5()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(line(24., 0.22))
                    .child(line(32., 0.12))
                    .child(line(28., 0.12))
                    .child(line(30., 0.12)),
            )
            .child(content_pane())
            .into_any_element();
        let list_preview = div()
            .size_full()
            .flex()
            .child(
                div()
                    .w(px(64.))
                    .h_full()
                    .bg(theme.sidebar)
                    .border_r_1()
                    .border_color(theme.sidebar_border)
                    .p_1p5()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(div().w(px(22.)).h(px(3.)).rounded_full().bg(theme.primary.opacity(0.75)))
                    .child(line(42., 0.14))
                    .child(line(34., 0.10))
                    .child(div().mt(px(3.)).w(px(18.)).h(px(3.)).rounded_full().bg(theme.primary.opacity(0.75)))
                    .child(line(38., 0.14))
                    .child(div().mt(px(3.)).w(px(16.)).h(px(3.)).rounded_full().bg(theme.primary.opacity(0.75)))
                    .child(line(32., 0.14)),
            )
            .child(content_pane())
            .into_any_element();
        let sidebar_layout_section = div()
            .py_2()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().text_size(TEXT).child(t("Layout")))
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(t("Choose where the toolbar appears in the sidebar.")),
                    ),
            )
            .child(
                div()
                    .grid()
                    .grid_cols(3)
                    .gap_3()
                    .child(layout_card(
                        "sidebar-layout-bottom",
                        "Bottom",
                        "Show the toolbar at the bottom",
                        crate::threads::SidebarLayout::Bottom,
                        bottom_preview,
                    ))
                    .child(layout_card(
                        "sidebar-layout-left",
                        "Left",
                        "Show a vertical toolbar on the left",
                        crate::threads::SidebarLayout::Left,
                        left_preview,
                    ))
                    .child(layout_card(
                        "sidebar-layout-list",
                        "Hidden",
                        "Hide the toolbar and show all sections in one list",
                        crate::threads::SidebarLayout::List,
                        list_preview,
                    )),
            );
        let sidebar_toggle = |id: &'static str,
                              label: &'static str,
                              hint: &'static str,
                              tab: crate::agent_panel::SidebarTab,
                              checked: bool| {
            let weak = panel.downgrade();
            Self::row(
                label,
                Some(t(hint).into()),
                Switch::new(id)
                    .checked(checked)
                    .disabled(checked && enabled_count <= 1)
                    .on_click(cx.listener(move |_, enabled: &bool, _, cx| {
                        let enabled = *enabled;
                        weak.update(cx, |panel, cx| panel.set_sidebar_tab_enabled(tab, enabled, cx))
                            .ok();
                        cx.notify();
                    }))
                    .into_any_element(),
                cx,
            )
        };
        let sidebar = Self::card(
            div()
                .child(sidebar_layout_section)
                .child(div().my_2().h(px(1.)).bg(theme.border))
                .child(sidebar_toggle(
                    "sidebar-show-projects",
                    "Projects",
                    "Show project folders and their threads in the sidebar.",
                    crate::agent_panel::SidebarTab::Projects,
                    sidebar_tabs.projects,
                ))
                .child(sidebar_toggle(
                    "sidebar-show-bots",
                    "Bots",
                    "Show Bots in the sidebar and picker. Scheduled tasks keep running when turned off.",
                    crate::agent_panel::SidebarTab::Bots,
                    sidebar_tabs.bots,
                ))
                .child(sidebar_toggle(
                    "sidebar-show-terminal",
                    "Terminal",
                    "Show the Terminal workspace with pages, tabs, and split panes in the sidebar.",
                    crate::agent_panel::SidebarTab::Terminal,
                    sidebar_tabs.terminal,
                ))
                .child({
                    let weak = panel.downgrade();
                    Self::row(
                        "Usage",
                        Some(t("Show the Usage button in the sidebar. You can always open it with ⇧⌘U.").into()),
                        Switch::new("sidebar-show-usage")
                            .checked(sidebar_usage)
                            .on_click(cx.listener(move |_, enabled: &bool, _, cx| {
                                let enabled = *enabled;
                                weak.update(cx, |panel, cx| panel.set_sidebar_usage(enabled, cx))
                                    .ok();
                                cx.notify();
                            }))
                            .into_any_element(),
                        cx,
                    )
                }),
            cx,
        );
        let auto_archive_days = panel.read(cx).auto_archive_days();
        let archive_label = |days: Option<u16>| match days {
            None => t("Off").to_string(),
            Some(d) => tf("{days} days", &[("days", d.to_string())]),
        };
        let auto_archive_menu = Button::new("auto-archive-days")
            .outline()
            .app_label(archive_label(auto_archive_days))
            .dropdown_caret(true)
            .dropdown_menu({
                let weak = panel.downgrade();
                move |mut menu, _, _| {
                    for &choice in crate::threads::AUTO_ARCHIVE_PRESETS {
                        let weak = weak.clone();
                        let label = match choice {
                            None => t("Off").to_string(),
                            Some(d) => tf("{days} days", &[("days", d.to_string())]),
                        };
                        menu = menu.item(
                            crate::style::menu_item(label)
                                .checked(auto_archive_days == choice)
                                .on_click(move |_, _, cx| {
                                    weak.update(cx, |panel, cx| panel.set_auto_archive_days(choice, cx)).ok();
                                }),
                        );
                    }
                    menu
                }
            });
        let idle_compaction = panel.read(cx).idle_compaction();
        let idle_compaction_menu = Button::new("idle-compaction")
            .outline()
            .app_label(t(idle_compaction.label()))
            .dropdown_caret(true)
            .dropdown_menu({
                let weak = panel.downgrade();
                move |mut menu, _, _| {
                    for choice in crate::threads::IdleCompaction::ALL {
                        let weak = weak.clone();
                        menu = menu.item(
                            crate::style::menu_item(t(choice.label()))
                                .checked(idle_compaction == choice)
                                .on_click(move |_, _, cx| {
                                    weak.update(cx, |panel, cx| panel.set_idle_compaction(choice, cx)).ok();
                                }),
                        );
                    }
                    menu
                }
            });
        let conversations = Self::card(
            div()
                .child(Self::row(
                    "Auto-archive inactive threads",
                    Some(t("Archive threads with no activity after this long. Sending a message unarchives them.").into()),
                    auto_archive_menu.into_any_element(),
                    cx,
                ))
                .child(Self::row(
                    "Compact idle threads",
                    Some(t("When to compact an idle Claude thread over 200k tokens to avoid re-reading an expired cache.").into()),
                    idle_compaction_menu.into_any_element(),
                    cx,
                )),
            cx,
        );
        let startup = self.render_startup(window, cx);
        let language = Self::row(
            "Language",
            Some(t("Follows the system unless you pick one.").into()),
            language_menu.into_any_element(),
            cx,
        );
        div()
            .child(Self::heading("General", cx))
            .child(Self::card(language, cx))
            .child(div().mt_6().child(Self::heading("Conversations", cx)))
            .child(conversations)
            .child(div().mt_6().child(Self::heading("Toolbar", cx)))
            .child(sidebar)
            .child(startup)
            .into_any_element()
    }

    fn render_startup(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let Some(state) = &self.device_state else {
            return div().when_some(self.device_error.clone(), |view, err| view.child(Self::error_banner(err, cx)));
        };
        let input = self.port_input.get_or_insert_with(|| cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(state.default_port.to_string());
            if let Some(port) = state.configured_port {
                input.set_value(port.to_string(), window, cx);
            }
            input
        })).clone();
        let port_override = state.port_override;
        let mut hint = t("Leave blank to use the default. Restart the CodeAny background service to apply changes.").to_string();
        if let Some(port) = state.port {
            hint.push(' ');
            hint.push_str(&tf("Listening on TCP {port}.", &[("port", port.to_string())]));
        }
        let port_control = div().flex().items_center().gap_2()
            .child(div().w(px(96.)).child(Input::new(&input).disabled(port_override.is_some())))
            .child(Button::new("save-device-port").outline().app_label(t("Save"))
                .disabled(port_override.is_some())
                .on_click(cx.listener(move |this, _, _, cx| {
                    let value = input.read(cx).value();
                    let value = value.trim();
                    let port = if value.is_empty() {
                        None
                    } else if let Ok(port) = value.parse::<std::num::NonZeroU16>() {
                        Some(port)
                    } else {
                        this.port_error = Some(t("Enter a port from 1 to 65535.").into());
                        this.port_saved = false;
                        cx.notify();
                        return;
                    };
                    cx.spawn(async move |this, cx| {
                        let result = device_call::<()>("devices.save_port", json!(port)).await;
                        this.update(cx, |this, cx| {
                            this.port_saved = result.is_ok();
                            this.port_error = result.err().map(|err| err.to_string());
                            cx.notify();
                        }).ok();
                    }).detach();
                    cx.notify();
                })))
            .into_any_element();
        let autostart = self.autostart.get_or_insert_with(|| crate::autostart::enabled().map_err(|err| err.to_string()));
        let login = Self::row(
            "Launch CodeAny at login",
            None,
            Switch::new("launch-at-login")
                .checked(matches!(autostart, Ok(true)))
                .disabled(autostart.is_err())
                .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                    match crate::autostart::set_enabled(*enabled) {
                        Ok(()) => {
                            this.autostart = Some(Ok(*enabled));
                            this.autostart_error = None;
                        }
                        Err(err) => this.autostart_error = Some(err.to_string()),
                    }
                    cx.notify();
                }))
                .into_any_element(),
            cx,
        );
        let background = Self::row(
            "Keep running after closing",
            Some(t("Threads, scheduled tasks and other devices' requests go on without a window. Quit CodeAny Completely stops it.").into()),
            Switch::new("run-in-background")
                .checked(crate::background::enabled())
                .on_click(cx.listener(|_, enabled: &bool, _, cx| {
                    crate::background::set_enabled(*enabled);
                    crate::set_app_menus(cx);
                    cx.notify();
                }))
                .into_any_element(),
            cx,
        );
        let content = div()
            .child(Self::row("Device connection port", Some(hint), port_control, cx))
            .when(port_override.is_some(), |this| this.child(
                div().text_size(TEXT).child(t("Managed by CODEANY_PEER_PORT.")),
            ))
            .when(self.port_saved, |this| this.child(
                div().text_size(TEXT).child(t("Port saved. Restart the CodeAny background service to apply it.")),
            ))
            .when_some(self.port_error.clone(), |this, err| this.child(Self::error_banner(err, cx)))
            .when_some(state.listen_error.clone(), |this, err| this.child(Self::error_banner(
                format!("{} {err}", t("Could not listen for device connections.")),
                cx,
            )))
            .child(login)
            .child(background)
            .when_some(
                self.autostart_error.clone().or_else(|| self.autostart.as_ref()?.as_ref().err().cloned()),
                |this, err| this.child(Self::error_banner(err, cx)),
            );
        Self::card(content, cx).mt_4()
    }

    /// A small picture of a theme: sidebar strip, accent dot and text lines.
    fn theme_preview(p: &Palette, radius: Pixels) -> impl IntoElement {
        let color = |text: &str| -> Hsla {
            let (r, g, b, a) = themes::parse_color(text).unwrap_or_default();
            Rgba { r, g, b, a }.into()
        };
        let line = |w: f32, c: Hsla| div().w(px(w)).h(px(5.)).rounded_full().bg(c);
        div()
            .size_full()
            .flex()
            .rounded(radius)
            .bg(color(p.bg))
            .child(
                div()
                    .w(relative(0.3))
                    .h_full()
                    .rounded_tl(radius)
                    .rounded_bl(radius)
                    .bg(color(p.sidebar.unwrap_or(p.bg2))),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(8.))
                    .child(div().size(px(7.)).rounded_full().bg(color(p.accent)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(line(72., color(p.fg)))
                            .child(line(56., color(p.fg)))
                            .child(line(40., color(p.fg_dim))),
                    ),
            )
    }

    fn render_appearance(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        // Match the dialog's width clamp when choosing how many previews fit.
        let inset = window_paddings(window);
        let dialog_width = px(WIDTH).min(
            window.viewport_size().width - inset.left - inset.right - theme.spacing_tokens().lg * 2.,
        );
        let grid_width = dialog_width
            - px(NAV_WIDTH)
            - (CONTENT_PADDING + CARD_PADDING.to_pixels(window.rem_size()) + FRAME_BORDER * 2.) * 2.;
        let column_gap = px(20.);
        let columns =
            (((grid_width + column_gap) / (THEME_CARD_MIN_WIDTH + column_gap)) as u16).clamp(1, 3);
        let card_radius = theme.radius_lg;
        let preview_radius = (card_radius - CARD_BORDER).max(px(0.));
        // The theme of the workspace this window shows.
        let current = self.agent_panel.upgrade().map(|p| p.read(cx).theme_choice()).unwrap_or_else(|| style::choice(cx));
        let weak = self.agent_panel.clone();
        let card = |id: &'static str, name: &'static str, preview: AnyElement, selected: bool| {
            let weak = weak.clone();
            div()
                .id(id)
                .flex()
                .flex_col()
                .gap_2()
                .cursor_pointer()
                .child(
                    div()
                        .h(px(108.))
                        .rounded(card_radius)
                        .overflow_hidden()
                        .border(CARD_BORDER)
                        .border_color(if selected { theme.primary } else { theme.border })
                        .child(preview),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(TEXT)
                        .child(name)
                        .when(selected, |this| {
                            this.child(Icon::new(IconName::Check).size(ICON).text_color(theme.primary))
                        }),
                )
                .on_click(move |_, window, cx| {
                    let id = id.to_string();
                    weak.update(cx, |panel, cx| panel.set_theme(id, window, cx)).ok();
                })
        };

        // "System" shows both halves of CodeAny's own light and dark look.
        let system_preview = div()
            .size_full()
            .flex()
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .rounded_tl(preview_radius)
                    .rounded_bl(preview_radius)
                    .bg(rgb(0xf7f7f8)),
            )
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .rounded_tr(preview_radius)
                    .rounded_br(preview_radius)
                    .bg(rgb(0x18181b)),
            )
            .into_any_element();

        let grid = div()
            .py_4()
            .grid()
            .grid_cols(columns)
            .gap_x(column_gap)
            .gap_y(px(22.))
            .child(card("system", t("System"), system_preview, current == "system"))
            .children(THEMES.iter().map(|p| {
                card(
                    p.id,
                    p.name,
                    Self::theme_preview(p, preview_radius).into_any_element(),
                    current == p.id,
                )
            }));
        div()
            .child(Self::heading("Appearance", cx))
            .child(self.render_typography(cx))
            .child(Self::subheading("Theme", cx))
            .child(
                div()
                    .mb_2()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("For the workspace this window shows; each keeps its own.")),
            )
            .child(Self::card(grid, cx))
            .into_any_element()
    }

    fn render_typography(&self, cx: &App) -> impl IntoElement {
        let typography = style::typography(cx);
        let fonts_panel = self.agent_panel.clone();
        let sizes_panel = self.agent_panel.clone();
        let font_picker = Button::new("appearance-font")
            .w(px(200.))
            .app_label(typography.family.as_deref().unwrap_or(t("System")))
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, cx| {
                let selected = style::typography(cx).family;
                let families = cx.text_system().all_font_names().into_iter()
                    .filter(|name| !name.is_empty() && !name.starts_with('.'))
                    .map(Some);
                menu = menu.min_w(px(220.)).max_h(px(360.)).scrollable(true);
                for family in std::iter::once(None).chain(families) {
                    let panel = fonts_panel.clone();
                    let label = family.as_deref().unwrap_or(t("System")).to_owned();
                    menu = menu.item(style::menu_item(label).checked(family == selected)
                        .on_click(move |_, _, cx| {
                            let mut typography = style::typography(cx);
                            typography.family = family.clone();
                            panel.update(cx, |panel, cx| panel.set_typography(typography, cx)).ok();
                        }));
                }
                menu
            });
        let size_picker = Button::new("appearance-text-size")
            .w(px(96.))
            .app_label(format!("{} px", typography.size))
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, cx| {
                let selected = style::typography(cx).size;
                for size in style::Typography::SIZES {
                    let panel = sizes_panel.clone();
                    menu = menu.item(style::menu_item(format!("{size} px")).checked(size == selected)
                        .on_click(move |_, _, cx| {
                            let mut typography = style::typography(cx);
                            typography.size = size;
                            panel.update(cx, |panel, cx| panel.set_typography(typography, cx)).ok();
                        }));
                }
                menu
            });

        let content_width_panel = self.agent_panel.clone();
        let composer_width_panel = self.agent_panel.clone();
        let content_width_picker = Button::new("appearance-content-width")
            .w(px(160.))
            .app_label(t(typography.content_width.label()))
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, cx| {
                let selected = style::typography(cx).content_width;
                for preset in style::WidthPreset::ALL {
                    let panel = content_width_panel.clone();
                    menu = menu.item(style::menu_item(t(preset.label()).to_owned()).checked(preset == selected)
                        .on_click(move |_, _, cx| {
                            let mut typography = style::typography(cx);
                            typography.content_width = preset;
                            panel.update(cx, |panel, cx| panel.set_typography(typography, cx)).ok();
                        }));
                }
                menu
            });
        let composer_width_picker = Button::new("appearance-composer-width")
            .w(px(160.))
            .app_label(t(typography.composer_width.label()))
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, cx| {
                let selected = style::typography(cx).composer_width;
                for preset in style::WidthPreset::ALL {
                    let panel = composer_width_panel.clone();
                    menu = menu.item(style::menu_item(t(preset.label()).to_owned()).checked(preset == selected)
                        .on_click(move |_, _, cx| {
                            let mut typography = style::typography(cx);
                            typography.composer_width = preset;
                            panel.update(cx, |panel, cx| panel.set_typography(typography, cx)).ok();
                        }));
                }
                menu
            });

        let rows = div()
            .child(Self::row("Font", None, font_picker.into_any_element(), cx))
            .child(Self::row("Text size", None, size_picker.into_any_element(), cx))
            .child(Self::row("Content width", None, content_width_picker.into_any_element(), cx))
            .child(Self::row("Input width", None, composer_width_picker.into_any_element(), cx));
        div().child(Self::subheading("Typography", cx).mt_0()).child(Self::card(rows, cx))
    }

    fn open_agent_editor(&mut self, agent: &str, name: &str, detected: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let device = self.agent_device.clone();
        let placeholder = "/path/to/agent".to_string();
        let (command, custom_command, env, args_vec, editable, builtin, loading) = if device.is_none() {
            // The executable in use: the one chosen here, else the one found.
            let custom = crate::agl_bridge::agent_command(agent);
            let custom_command = custom.is_some();
            let command = custom.or_else(|| detected.clone()).unwrap_or_default();
            let env = crate::agl_bridge::agent_env(agent);
            let args_vec = self
                .agent_panel
                .upgrade()
                .map(|panel| panel.read(cx).agent_args(agent))
                .unwrap_or_default();
            let editable = crate::agl_bridge::agent_command_editable(agent);
            let builtin = crate::agl_bridge::builtin_agent_ids().contains(agent);
            (command, custom_command, env, args_vec, editable, builtin, false)
        } else {
            let command = detected.clone().unwrap_or_default();
            let editable = crate::agl_bridge::agent_command_editable(agent);
            let builtin = crate::agl_bridge::builtin_agent_ids().contains(agent);
            (command, false, Vec::new(), Vec::new(), editable, builtin, true)
        };
        let env_text_str = env_text(&env);
        let args_text = args_vec.join("\n");
        let path = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(placeholder);
            input.set_value(command.clone(), window, cx);
            input
        });
        let args_input = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(3, 8).placeholder("--flag\nvalue");
            input.set_value(args_text, window, cx);
            input
        });
        let env_input = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(3, 8).placeholder("ANTHROPIC_BASE_URL=https://…\nMY_API_KEY");
            input.set_value(env_text_str, window, cx);
            input
        });
        let name_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(name.to_string(), window, cx);
            input
        });
        self.agent_editor = Some(AgentEditor {
            device: device.clone(),
            id: agent.to_string(),
            source: None,
            new_protocol: None,
            name: name_input,
            original_name: name.to_string(),
            path,
            args: args_input,
            env: env_input,
            original_command: command,
            custom_command,
            original_env: env,
            original_args: args_vec,
            editable,
            builtin,
            loading,
            icon: IconChoice::Keep,
            error: None,
            saving: false,
            confirm_delete: false,
        });
        if loading {
            let agent_id = agent.to_string();
            let fetch_device = device.clone();
            let detected_fallback = detected;
            let load = crate::agl_bridge::agent_config_on(fetch_device.clone(), agent_id.clone());
            cx.spawn_in(window, async move |this, cx| {
                let result = load.await;
                this.update_in(cx, |this, window, cx| {
                    let Some(editor) = &mut this.agent_editor else { return };
                    if editor.id != agent_id || editor.device != fetch_device || editor.is_draft() {
                        return;
                    }
                    editor.loading = false;
                    match result {
                        Ok(cfg) => {
                            let cmd = cfg.command.or(detected_fallback).unwrap_or_default();
                            editor.custom_command = cfg.custom_command;
                            editor.original_command = cmd.clone();
                            editor.original_env = cfg.env.clone();
                            editor.original_args = cfg.args.clone();
                            editor.editable = cfg.editable;
                            editor.builtin = cfg.builtin;
                            let args_str = cfg.args.join("\n");
                            let env_str = env_text(&cfg.env);
                            editor.path.update(cx, |input, cx| input.set_value(cmd, window, cx));
                            editor.args.update(cx, |input, cx| input.set_value(args_str, window, cx));
                            editor.env.update(cx, |input, cx| input.set_value(env_str, window, cx));
                        }
                        Err(err) => {
                            let msg = format!("{err:#}");
                            editor.error = Some(if msg.contains("unknown method") || msg.contains("unknown service") {
                                t("Update CodeAny on that device to edit its agents.").to_string()
                            } else {
                                msg
                            });
                        }
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        cx.notify();
    }

    fn add_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = crate::ids::new(crate::ids::AGENT);
        let device = self.agent_device.clone();
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("/path/to/agent".to_string()));
        let args = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 8).placeholder("--flag\nvalue"));
        let env = cx.new(|cx| TextareaState::new(window, cx).auto_grow(3, 8).placeholder("ANTHROPIC_BASE_URL=https://…\nMY_API_KEY"));
        let name = cx.new(|cx| InputState::new(window, cx));
        name.update(cx, |input, cx| input.focus(window, cx));
        self.agent_editor = Some(AgentEditor {
            device,
            id,
            source: None,
            new_protocol: Some(agl::agents::Protocol::Acp),
            name,
            original_name: String::new(),
            path,
            args,
            env,
            original_command: String::new(),
            custom_command: false,
            original_env: Vec::new(),
            original_args: Vec::new(),
            editable: true,
            builtin: false,
            loading: false,
            icon: IconChoice::Keep,
            error: None,
            saving: false,
            confirm_delete: false,
        });
        cx.notify();
    }

    fn duplicate_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.agent_editor else { return };
        if editor.saving || editor.source.is_some() {
            return;
        }
        let source = editor.id.clone();
        // What it copies is noted when it is saved, not in its id.
        editor.id = crate::ids::new(crate::ids::AGENT);
        editor.source = Some(source.clone());
        let title = tf("{name} (copy)", &[("name", editor.name.read(cx).value().trim().to_string())]);
        editor.name.update(cx, |input, cx| {
            input.set_value(title, window, cx);
            input.focus(window, cx);
        });
        // Keep the variable names visible without activating any source credentials.
        let template = editor.env.read(cx).value().lines().filter_map(|line| {
            let line = line.trim().strip_prefix("export ").unwrap_or(line.trim());
            let key = line.split('=').next()?.trim();
            (!key.is_empty() && !key.starts_with('#')).then(|| format!("# {key}="))
        }).collect::<Vec<_>>().join("\n");
        editor.env.update(cx, |input, cx| input.set_value(template, window, cx));
        if matches!(editor.icon, IconChoice::Keep) {
            if let Some(path) = crate::agent_icons::custom_icon(&source) {
                editor.icon = IconChoice::Picked(path);
            }
        }
        editor.error = None;
        cx.notify();
    }

    fn pick_agent_icon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Choose picture").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let Some(path) = paths.into_iter().find(|p| crate::threads::is_image_path(p)) else { return };
            this.update(cx, |this, cx| {
                if let Some(editor) = &mut this.agent_editor {
                    editor.icon = IconChoice::Picked(path);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Save the open agent's icon, arguments and executable; agents are
    /// then detected again, so the list shows the executable in use.
    fn save_agent(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.agent_editor else { return };
        if editor.loading || editor.saving {
            return;
        }
        let device = editor.device.clone();
        let id = editor.id.clone();
        let source = editor.source.clone();
        let new_protocol = editor.new_protocol;
        let name = editor.name.read(cx).value().trim().to_string();
        if name.is_empty() {
            editor.error = Some(t("Enter an agent name.").into());
            cx.notify();
            return;
        }
        let command = editor.path.read(cx).value().trim().to_string();
        if new_protocol.is_some() && command.is_empty() {
            editor.error = Some(t("Enter an executable path or command.").into());
            cx.notify();
            return;
        }
        let args: Vec<String> = editor
            .args
            .read(cx)
            .value()
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        let env = match parse_env(&editor.env.read(cx).value()) {
            Ok(env) => env,
            Err(err) => {
                editor.error = Some(err);
                cx.notify();
                return;
            }
        };
        let icon = std::mem::replace(&mut editor.icon, IconChoice::Keep);
        let icon_result = match &icon {
            IconChoice::Keep => Ok(()),
            IconChoice::Picked(path) => crate::agent_icons::set_custom_icon(&id, Some(path)),
            IconChoice::Reset => crate::agent_icons::set_custom_icon(&id, None),
        };
        if let Err(err) = icon_result {
            editor.error = Some(tf("Cannot use this picture: {err}", &[("err", err.to_string())]));
            cx.notify();
            return;
        }
        let created = source.is_some() || new_protocol.is_some();
        let command_changed = command != editor.original_command;
        let env_changed = env != editor.original_env;
        let args_changed = args != editor.original_args;
        let launch_changed = created || command_changed || env_changed || name != editor.original_name;
        if device.is_none() && !launch_changed {
            if let Some(panel) = self.agent_panel.upgrade() {
                panel.update(cx, |panel, cx| panel.set_agent_args(&id, args, cx));
            }
            self.agent_editor = None;
            self.agent_tests.remove(&id);
            cx.refresh_windows();
            cx.notify();
            return;
        }
        if device.is_some() && !launch_changed && !args_changed {
            self.agent_editor = None;
            self.agent_tests.remove(&id);
            cx.refresh_windows();
            cx.notify();
            return;
        }
        editor.saving = true;
        editor.error = None;
        // An executable found on the PATH and left alone stays looked up.
        let command = (created || command_changed || editor.custom_command).then_some(command);
        let save = crate::agl_bridge::set_agent_launch_on(
            device.clone(),
            id.clone(),
            source,
            new_protocol,
            name,
            command,
            env,
            args.clone(),
            launch_changed,
        );
        cx.spawn(async move |this, cx| {
            let result = save.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.agent_editor = None;
                        this.agent_tests.remove(&id);
                        if let Some(panel) = this.agent_panel.upgrade() {
                            panel.update(cx, |panel, cx| {
                                if device.is_none() {
                                    panel.set_agent_args(&id, args, cx);
                                }
                                if created {
                                    panel.set_agent_enabled_on(device.as_deref(), &id, true, cx);
                                }
                                match device.clone() {
                                    None => panel.redetect_local_agents(cx),
                                    Some(machine) => panel.load_device_agents(machine, true, cx),
                                }
                            });
                        }
                    }
                    Err(err) => {
                        if let Some(editor) = &mut this.agent_editor {
                            editor.saving = false;
                            let msg = format!("{err:#}");
                            editor.error = Some(if msg.contains("unknown method") || msg.contains("unknown service") {
                                t("Update CodeAny on that device to edit its agents.").to_string()
                            } else {
                                msg
                            });
                        }
                    }
                }
                cx.refresh_windows();
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn delete_agent(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.agent_editor else { return };
        if editor.loading || editor.saving || !editor.confirm_delete || editor.is_draft() {
            return;
        }
        let device = editor.device.clone();
        let id = editor.id.clone();
        editor.saving = true;
        editor.error = None;
        let delete = crate::agl_bridge::delete_agent_on(device.clone(), id.clone());
        cx.spawn(async move |this, cx| {
            let result = delete.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.agent_editor = None;
                        this.agent_tests.remove(&id);
                        if let Some(panel) = this.agent_panel.upgrade() {
                            panel.update(cx, |panel, cx| {
                                if device.is_none() {
                                    panel.set_agent_args(&id, Vec::new(), cx);
                                }
                                panel.set_agent_enabled_on(device.as_deref(), &id, false, cx);
                                match device.clone() {
                                    None => panel.redetect_local_agents(cx),
                                    Some(machine) => panel.load_device_agents(machine, true, cx),
                                }
                            });
                        }
                    }
                    Err(err) => {
                        if let Some(editor) = &mut this.agent_editor {
                            editor.saving = false;
                            editor.error = Some(format!("{err:#}"));
                        }
                    }
                }
                cx.notify();
            }).ok();
        }).detach();
        cx.notify();
    }

    /// Send the agent one short prompt, the way a thread would, and time it.
    fn test_agent(&mut self, agent: String, cx: &mut Context<Self>) {
        let device = self.agent_device.clone();
        // The arguments being edited, saved or not; the executable must be
        // saved first (agl reads it from its own configuration).
        let args = match &self.agent_editor {
            Some(editor) if editor.id == agent => editor
                .args
                .read(cx)
                .value()
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect(),
            _ if device.is_none() => self.agent_panel.upgrade().map(|p| p.read(cx).agent_args(&agent)).unwrap_or_default(),
            _ => Vec::new(),
        };
        self.agent_tests.insert(agent.clone(), AgentTest::Running);
        let test = crate::agl_bridge::test_agent_on(device.clone(), agent.clone(), args);
        cx.spawn(async move |this, cx| {
            let result = test.await;
            this.update(cx, |this, cx| {
                if this.agent_device != device {
                    return;
                }
                this.agent_tests.insert(
                    agent,
                    match result {
                        Ok(took) => AgentTest::Passed(took),
                        Err(err) => AgentTest::Failed(format!("{err:#}")),
                    },
                );
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Run agl's command for `agent` in a terminal under its row, then look
    /// at the target machine's agents again.
    fn run_agent_operation(&mut self, agent: String, kind: AgentOperationKind, command: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_operation.as_ref().is_some_and(|operation| !operation.finished) {
            return;
        }
        let device = self.agent_device.clone();
        let terminal = crate::terminal::TerminalView::installer_on(device.clone(), command.clone(), cx)
            .map_err(|err| format!("{err:#}"));
        let open_url = terminal.as_ref().ok().map(|terminal| {
            cx.subscribe(terminal, |_, _, event: &crate::terminal::TerminalOpenUrl, cx| {
                let url = event.url.clone();
                let Some(machine) = event.machine.clone() else {
                    cx.open_url(&url);
                    return;
                };
                if !crate::browser_host::is_loopback_url(&url) {
                    cx.open_url(&url);
                    return;
                }
                let (tx, rx) = futures::channel::oneshot::channel();
                crate::agl_bridge::runtime().spawn(async move {
                    let resolved = crate::browser_host::resolve_local_browser_url(&machine, &url).await;
                    let _ = tx.send(resolved);
                });
                cx.spawn(async move |_, cx| {
                    if let Ok(Ok(local_url)) = rx.await {
                        let _ = cx.update(|cx| cx.open_url(&local_url));
                    }
                })
                .detach();
            })
        });
        let exit = terminal.as_ref().ok().map(|terminal| {
            terminal.read(cx).focus_handle(cx).focus(window, cx);
            let agent = agent.clone();
            let op_device = device.clone();
            cx.subscribe(terminal, move |this, _, exited: &crate::terminal::TerminalExited, cx| {
                let succeeded = exited.success == Some(true);
                if let Some(operation) = &mut this.agent_operation {
                    operation.finished = true;
                    operation.failed = !succeeded;
                }
                // A new install is offered right away, as an added agent is.
                if succeeded && kind == AgentOperationKind::Install {
                    if let Some(panel) = this.agent_panel.upgrade() {
                        panel.update(cx, |panel, cx| panel.set_agent_enabled_on(op_device.as_deref(), &agent, true, cx));
                    }
                }
                cx.notify();
                let agent = agent.clone();
                let reload_device = op_device.clone();
                cx.spawn(async move |this, cx| {
                    crate::agl_bridge::reload_environment_on(reload_device.clone()).await;
                    this.update(cx, |this, cx| {
                        this.agent_panel
                            .update(cx, |panel, cx| match reload_device.clone() {
                                None => panel.redetect_local_agents(cx),
                                Some(machine) => panel.load_device_agents(machine, true, cx),
                            })
                            .ok();
                        if this.agent_device == reload_device {
                            this.check_agent_updates(cx);
                        }
                    })
                    .ok();
                    if !succeeded {
                        return;
                    }
                    // It worked: the output has nothing more to say. A
                    // failure stays open to read.
                    cx.background_executor().timer(std::time::Duration::from_millis(1500)).await;
                    this.update(cx, |this, cx| {
                        let same = this.agent_operation.as_ref().is_some_and(|operation| {
                            operation.device == reload_device
                                && operation.agent == agent
                                && operation.kind == kind
                                && operation.finished
                                && !operation.failed
                        });
                        if same {
                            this.agent_operation = None;
                            cx.notify();
                        }
                    })
                    .ok();
                })
                .detach();
            })
        });
        let finished = terminal.is_err();
        self.agent_uninstall = None;
        if kind == AgentOperationKind::Uninstall && self.agent_editor.as_ref().is_some_and(|editor| editor.id == agent) {
            self.agent_editor = None;
        }
        self.agent_operation = Some(AgentOperation {
            device,
            agent,
            kind,
            command,
            terminal,
            tab: None,
            finished,
            failed: finished,
            _exit: exit,
            _open_url: open_url,
        });
        cx.notify();
    }

    /// Ask for the agents' newest published versions (one request per
    /// agent): when the page opens, on Detect again and after an operation.
    fn check_agent_updates(&mut self, cx: &mut Context<Self>) {
        if matches!(self.agent_updates, AgentUpdates::Checking) {
            return;
        }
        let device = self.agent_device.clone();
        let previous = std::mem::replace(&mut self.agent_updates, AgentUpdates::Checking);
        let check = crate::agl_bridge::backend(device.as_deref()).check_updates();
        cx.spawn(async move |this, cx| {
            let result = check.await;
            this.update(cx, |this, cx| {
                if this.agent_device != device {
                    return;
                }
                this.agent_updates = match (result, previous) {
                    (Ok(updates), _) => AgentUpdates::Checked(updates),
                    // Offline: what the last check found still stands.
                    (Err(_), AgentUpdates::Checked(updates)) => AgentUpdates::Checked(updates),
                    (Err(_), _) => AgentUpdates::Checked(HashMap::new()),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// What the Agents section manages: the agents of the device picked above.
    fn agents_description(&self, cx: &Context<Self>) -> Div {
        let device = self.agent_device.clone();
        self.device_description(device, "Manage the local agents on this device.", "Manage the local agents on {device}.", cx)
    }

    /// A section's description, naming the device picked above it.
    pub(super) fn device_description(
        &self,
        device: Option<String>,
        here: &'static str,
        there: &'static str,
        cx: &Context<Self>,
    ) -> Div {
        let text = match device {
            None => t(here).to_owned(),
            Some(id) => {
                let name = self.agent_panel.upgrade()
                    .map_or_else(|| id.clone(), |panel| panel.read(cx).machine_name(&id, None));
                tf(there, &[("device", name)])
            }
        };
        div().text_size(TEXT).text_color(cx.theme().muted_foreground).child(text)
    }

    fn agents_for_device(&self, device: Option<&str>, cx: &App) -> Option<Vec<agl::protocol::AgentInfo>> {
        let panel = self.agent_panel.upgrade()?;
        match device {
            None => panel.read(cx).local_agents(),
            Some(machine) => match panel.read(cx).device_agents_result(machine) {
                Some(Ok(agents)) => Some(agents),
                _ => None,
            },
        }
    }

    fn render_agents(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let device = self.agent_device.clone();
        let result = self.agent_panel.upgrade().and_then(|panel| match device.as_deref() {
            None => panel.read(cx).local_agents_result(),
            Some(machine) => panel.read(cx).device_agents_result(machine),
        });
        if result.is_none() {
            // Nothing has looked on this machine yet; asking twice looks once.
            let panel = self.agent_panel.clone();
            let detect_device = device.clone();
            cx.defer(move |cx| {
                panel
                    .update(cx, |panel, cx| match detect_device {
                        None => panel.redetect_local_agents(cx),
                        Some(machine) => panel.load_device_agents(machine, false, cx),
                    })
                    .ok();
            });
        }
        if matches!(self.agent_updates, AgentUpdates::Unchecked) && matches!(result, Some(Ok(_))) {
            cx.defer_in(window, |this, _, cx| this.check_agent_updates(cx));
        }
        let checking_updates = matches!(self.agent_updates, AgentUpdates::Checking);
        let (status, status_color) = match &result {
            Some(Ok(_)) if checking_updates => (t("Checking for updates…").to_string(), theme.muted_foreground),
            Some(Ok(agents)) => {
                let count = agents.iter().filter(|agent| agent.available).count().to_string();
                (tf("Detected {n} agents", &[("n", count)]), theme.muted_foreground)
            }
            Some(Err(err)) => {
                let msg = if device.is_some() {
                    crate::agent_panel::display_error(err).to_string()
                } else {
                    t("Agents unavailable").to_string()
                };
                (msg, theme.danger)
            }
            None => (t("Detecting agents…").to_string(), theme.muted_foreground),
        };
        let retry_device = device.clone();
        let toolbar = div()
            .py_3()
            .flex()
            .items_center()
            .gap_2()
            .child(div().flex_1().min_w_0().text_size(TEXT).text_color(status_color).child(status))
            .child(
                Button::new("agents-retry")
                    .outline()
                    .app_icon(IconName::RefreshCw)
                    .app_label(t("Detect again"))
                    .disabled(result.is_none())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let target = retry_device.clone();
                        this.agent_panel
                            .update(cx, |panel, cx| match target {
                                None => panel.retry_local_agents(cx),
                                Some(machine) => panel.load_device_agents(machine, true, cx),
                            })
                            .ok();
                        this.check_agent_updates(cx);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("agent-add")
                    .outline()
                    .app_icon(IconName::Plus)
                    .app_label(t("Add agent"))
                    .disabled(
                        result.is_none()
                            || matches!(result, Some(Err(_)))
                            || self.agent_editor.as_ref().is_some_and(|editor| editor.saving || editor.is_draft()),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.add_agent(window, cx))),
            );
        let draft = self.agent_editor.as_ref()
            .filter(|editor| editor.is_draft())
            .map(|editor| self.render_agent_editor(&editor.id, cx));
        let section = div()
            .child(self.device_heading("Agents", DeviceFilter::Agents, cx))
            .child(self.agents_description(cx))
            .child(toolbar)
            .children(draft);
        let mut agents = match result {
            Some(Ok(agents)) => agents,
            Some(Err(err)) => {
                if device.is_some() {
                    return section.into_any_element();
                }
                return section
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(crate::agent_panel::display_error(&err))),
                    )
                    .into_any_element();
            }
            None => return section.into_any_element(),
        };
        agents.sort_by_key(|agent| {
            let builtin = crate::agl_bridge::builtin_agent_ids().contains(&agent.id);
            (builtin, builtin && !agent.available)
        });
        let installed_count = agents.iter().filter(|a| a.available).count();
        let not_installed_count = agents.len().saturating_sub(installed_count);
        let active_tab = self.agent_tab;
        let agent_tabs = div()
            .mb_3()
            .flex()
            .items_end()
            .gap_5()
            .border_b_1()
            .border_color(theme.border)
            .children(AgentTab::ALL.into_iter().map(|tab| {
                let selected = active_tab == tab;
                let count = match tab {
                    AgentTab::Installed => installed_count,
                    AgentTab::NotInstalled => not_installed_count,
                };
                div()
                    .id(SharedString::from(format!("agent-tab-{}", tab.label())))
                    .pb_2()
                    .mb(px(-1.))
                    .border_b_2()
                    .border_color(if selected { theme.primary } else { gpui_kit::transparent_black() })
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(TEXT)
                    .font_weight(if selected { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                    .text_color(if selected { theme.foreground } else { theme.muted_foreground })
                    .cursor_pointer()
                    .when(!selected, |this| this.hover(|this| this.text_color(theme.foreground)))
                    .child(t(tab.label()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(count.to_string()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.agent_tab != tab {
                            this.agent_tab = tab;
                            cx.notify();
                        }
                    }))
            }));
        let section = section.child(agent_tabs);
        let visible_agents: Vec<_> = agents
            .into_iter()
            .filter(|agent| {
                let has_open_op = self.agent_operation.as_ref().is_some_and(|op| {
                    op.device == device
                        && op.agent == agent.id
                        && op.tab.as_ref().and_then(WeakEntity::upgrade).is_none()
                });
                match active_tab {
                    AgentTab::Installed => agent.available,
                    AgentTab::NotInstalled => {
                        !agent.available
                            || (has_open_op
                                && self
                                    .agent_operation
                                    .as_ref()
                                    .is_some_and(|op| op.kind == AgentOperationKind::Install))
                    }
                }
            })
            .collect();
        if visible_agents.is_empty() {
            let empty = match active_tab {
                AgentTab::Installed => div()
                    .py_8()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(t("No agents installed yet")),
                    )
                    .when(not_installed_count > 0, |this| {
                        this.child(
                            Button::new("agent-tab-browse-uninstalled")
                                .outline()
                                .small()
                                .app_label(t("Browse not installed"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.agent_tab = AgentTab::NotInstalled;
                                    cx.notify();
                                })),
                        )
                    })
                    .into_any_element(),
                AgentTab::NotInstalled => div()
                    .py_8()
                    .flex()
                    .justify_center()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("All agents are installed"))
                    .into_any_element(),
            };
            return section.child(Self::card(empty, cx)).into_any_element();
        }
        let mut rows = div();
        for (ix, agent) in visible_agents.into_iter().enumerate() {
            let id = agent.id.clone();
            let editing = self.agent_editor.as_ref().is_some_and(|e| !e.is_draft() && e.id == id);
            let enabled = agent.available
                && self
                    .agent_panel
                    .upgrade()
                    .is_some_and(|p| p.read(cx).agent_enabled_on(device.as_deref(), &id));
            // The version says it runs; the executable is under Edit.
            let detail = match &agent.version {
                _ if !agent.available => t("Not installed").to_string(),
                Some(version) => version.clone(),
                None => t("Version unknown").to_string(),
            };
            let operation = self
                .agent_operation
                .as_ref()
                .filter(|operation| operation.device == device && operation.agent == id);
            let busy = self.agent_operation.as_ref().is_some_and(|operation| !operation.finished);
            // agl describes only its built-in agents, for the target platform.
            let install = agent.install.clone().unwrap_or_default();
            let update = match &self.agent_updates {
                AgentUpdates::Checked(updates) if agent.available => updates.get(&id).filter(|update| update.available).cloned(),
                _ => None,
            };
            let action = if !agent.available {
                install.install_command.clone().map(|command| (AgentOperationKind::Install, t("Install").to_string(), command))
            } else {
                update.as_ref().and_then(|update| {
                    let label = match &update.latest {
                        Some(version) => tf("Update to {version}", &[("version", version.clone())]),
                        None => t("Update").to_string(),
                    };
                    install.update_command.clone().map(|command| (AgentOperationKind::Update, label, command))
                })
            };
            // Nothing to run here: say what is new, or where to get it.
            let note = match (&action, &update) {
                (None, Some(update)) => update.latest.clone().map(|version| tf("{version} available", &[("version", version)])),
                _ => None,
            };
            let guide = (!agent.available && action.is_none()).then(|| install.guide.clone()).flatten();
            let detected = agent.path.clone();
            let switch_device = device.clone();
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
                        .child(div().when(!agent.available, |this| this.opacity(0.55)).child(agent_icon(&id, px(32.), cx)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(div().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(agent.name.clone()))
                                .child(
                                    div().flex().items_center().gap_2()
                                        .child(
                                            div().text_size(TEXT).text_color(theme.muted_foreground)
                                                .overflow_hidden().text_ellipsis().whitespace_nowrap().child(detail),
                                        )
                                        .when_some(note, |this, note| {
                                            this.child(div().text_size(TEXT).text_color(theme.muted_foreground).child(note))
                                        })
                                        .when_some(action, |this, (kind, label, command)| {
                                            let id = id.clone();
                                            this.child(
                                                Button::new(("agent-operation", ix))
                                                    .small()
                                                    .outline()
                                                    .app_label(label)
                                                    .disabled(busy)
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        this.run_agent_operation(id.clone(), kind, command.clone(), window, cx);
                                                    })),
                                            )
                                        })
                                        .when_some(guide, |this, guide| {
                                            this.child(
                                                Button::new(("agent-guide", ix))
                                                    .small()
                                                    .ghost()
                                                    .app_icon(IconName::ExternalLink)
                                                    .app_label(t("Install guide"))
                                                    .on_click(move |_, _, cx| cx.open_url(&guide)),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            // Only enabled agents are offered when starting or
                            // switching a thread.
                            Switch::new(SharedString::from(format!(
                                "enable-agent-{}-{id}",
                                device.as_deref().unwrap_or("local")
                            )))
                                .checked(enabled)
                                .disabled(!agent.available)
                                .on_click(cx.listener({
                                    let id = id.clone();
                                    move |this, on: &bool, _, cx| {
                                        if let Some(panel) = this.agent_panel.upgrade() {
                                            panel.update(cx, |panel, cx| {
                                                panel.set_agent_enabled_on(switch_device.as_deref(), &id, *on, cx);
                                            });
                                        }
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            Button::new(("edit-agent", ix))
                                .outline()
                                .app_label(t("Edit"))
                                .disabled(editing || self.agent_editor.as_ref().is_some_and(|editor| editor.saving))
                                .on_click(cx.listener({
                                    let id = id.clone();
                                    let name = agent.name.clone();
                                    move |this, _, window, cx| this.open_agent_editor(&id, &name, detected.clone(), window, cx)
                                })),
                        ),
                );
            if editing {
                row = row.child(self.render_agent_editor(&id, cx));
            }
            if let Some(operation) = operation.filter(|operation| operation.tab.as_ref().and_then(WeakEntity::upgrade).is_none()) {
                let terminal = operation.terminal.as_ref().ok().cloned();
                let op_title = match operation.device.as_deref() {
                    Some(m) => format!("{} · {}", remote::name_of(m), agent.name),
                    None => agent.name.clone(),
                };
                let output = match &operation.terminal {
                    Ok(terminal) => div().h(px(216.)).child(terminal.clone()).into_any_element(),
                    Err(error) => div().text_size(TEXT).text_color(theme.danger).child(error.clone()).into_any_element(),
                };
                let title = match (operation.kind, operation.finished) {
                    (_, true) if operation.failed => t("Failed"),
                    (_, true) => t("Finished"),
                    (AgentOperationKind::Install, _) => t("Installing…"),
                    (AgentOperationKind::Update, _) => t("Updating…"),
                    (AgentOperationKind::Uninstall, _) => t("Uninstalling…"),
                };
                row = row.child(
                    div().ml(px(44.)).flex().flex_col().gap_2()
                        .child(
                            div().flex().items_center().gap_2()
                                .child(
                                    div().flex_none().text_size(TEXT)
                                        .text_color(if operation.failed && operation.finished { theme.danger } else { theme.muted_foreground })
                                        .child(title),
                                )
                                .child(
                                    div().flex_1().min_w_0().text_size(TEXT)
                                        .overflow_hidden().text_ellipsis().whitespace_nowrap()
                                        .child(operation.command.clone()),
                                )
                                .when_some(terminal, |this, terminal| {
                                    this.child(
                                        Button::new("open-agent-operation-terminal")
                                            .small()
                                            .ghost()
                                            .app_label(t("Open in terminal"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let Some(panel) = this.agent_panel.upgrade() else { return };
                                                let Some(operation) = this.agent_operation.as_mut() else { return };
                                                if operation.tab.as_ref().and_then(WeakEntity::upgrade).is_some() {
                                                    return;
                                                }
                                                let tab = cx.new(|_| crate::surfaces::TerminalSurface::from_session(terminal.clone()));
                                                operation.tab = Some(tab.downgrade());
                                                panel.update(cx, |_, cx| {
                                                    cx.emit(crate::agent_panel::AgentPanelEvent::ShowAgentOperation(op_title.clone().into(), tab));
                                                });
                                                cx.notify();
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("close-agent-operation")
                                        .small()
                                        .ghost()
                                        .app_label(t("Close"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.agent_operation = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(output),
                );
            }
            rows = rows.child(row);
        }
        section.child(Self::card(rows, cx)).into_any_element()
    }

    fn render_agent_editor(&self, agent: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(editor) = &self.agent_editor else { return div().into_any_element() };
        let device = editor.device.clone();
        let editable = editor.editable;
        let device_agents = self.agents_for_device(device.as_deref(), cx);
        let installed = device_agents
            .as_ref()
            .is_some_and(|agents| agents.iter().any(|a| a.id == agent && a.available));
        // agl knows how this installation is removed.
        let uninstall_command = device_agents
            .as_ref()
            .and_then(|agents| agents.iter().find(|a| a.id == agent && a.available))
            .and_then(|a| a.install.as_ref().and_then(|install| install.uninstall_command.clone()));
        let busy = self.agent_operation.as_ref().is_some_and(|operation| !operation.finished);
        let confirm_uninstall = self.agent_uninstall.as_deref() == Some(agent);
        // Where the agent's CLI is, to open it in a terminal (e.g. to sign in).
        let cli = device_agents
            .as_ref()
            .and_then(|agents| agents.iter().find(|a| a.id == agent && a.available))
            .and_then(|a| a.path.clone());
        let test = self.agent_tests.get(agent).cloned();
        let testing = matches!(test, Some(AgentTest::Running));
        let test_error = match &test {
            Some(AgentTest::Failed(err)) => Some(err.clone()),
            _ => None,
        };
        let env_changed = parse_env(&editor.env.read(cx).value()).ok().as_ref() != Some(&editor.original_env);
        // The test runs what agl has saved.
        let path_changed = editor.loading
            || editor.new_protocol.is_some()
            || editor.source.is_some()
            || editor.path.read(cx).value().trim() != editor.original_command.trim()
            || env_changed;
        let test_line: AnyElement = match test {
            _ if editor.loading => div()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(t("Loading…"))
                .into_any_element(),
            _ if editor.new_protocol.is_some() => div().into_any_element(),
            _ if editor.source.is_some() => div()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(t("Save the copy before testing."))
                .into_any_element(),
            _ if path_changed => div()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(t(if env_changed { "Save to test with the new environment." } else { "Save to test the new executable." }))
                .into_any_element(),
            Some(AgentTest::Passed(took)) => div()
                .flex()
                .items_center()
                .gap_1()
                .text_size(TEXT)
                .text_color(theme.success)
                .child(Icon::new(IconName::CircleCheck).size(ICON).flex_none())
                .child(tf("Connected · {s}s", &[("s", format!("{:.1}", took.as_secs_f32()))]))
                .into_any_element(),
            // The output itself goes below the buttons.
            Some(AgentTest::Failed(_)) => div()
                .flex()
                .items_center()
                .gap_1()
                .text_size(TEXT)
                .text_color(theme.danger)
                .child(Icon::new(IconName::CircleAlert).size(ICON).flex_none())
                .child(t("Connection failed"))
                .into_any_element(),
            _ => div().into_any_element(),
        };
        let label = |text: &'static str| div().w(px(120.)).flex_none().pt(px(6.)).text_size(TEXT).child(t(text));
        let preview: AnyElement = match &editor.icon {
            IconChoice::Picked(path) => div()
                .size(px(40.))
                .rounded(px(9.))
                .overflow_hidden()
                .child(img(path.clone()).size_full().object_fit(ObjectFit::Cover))
                .into_any_element(),
            IconChoice::Reset => div().child(crate::agent_icons::builtin_icon(agent, px(40.), cx)).into_any_element(),
            IconChoice::Keep => agent_icon(agent, px(40.), cx),
        };
        let has_custom = match &editor.icon {
            IconChoice::Picked(_) => true,
            IconChoice::Reset => false,
            IconChoice::Keep => crate::agent_icons::custom_icon(agent).is_some(),
        };
        div()
            .when(!editor.is_draft(), |this| this.ml(px(44.)))
            .when(editor.is_draft(), |this| this.mb_3())
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .flex()
            .flex_col()
            .gap_3()
            .when_some(editor.new_protocol, |this, selected| {
                use agl::agents::Protocol;
                let protocols = [
                    ("ACP", Protocol::Acp),
                    ("Claude Code", Protocol::Claude),
                    ("Codex", Protocol::Codex),
                    ("Cursor Agent", Protocol::Cursor),
                    ("Pi", Protocol::Pi),
                ];
                let name = protocols.iter().find(|(_, protocol)| *protocol == selected)
                    .map(|(name, _)| *name).unwrap_or("ACP");
                let settings = cx.entity().downgrade();
                this.child(
                    div().flex().items_start().gap_2()
                        .child(label("Connection method"))
                        .child(
                            Button::new("agent-protocol")
                                .outline()
                                .app_label(name)
                                .dropdown_caret(true)
                                .disabled(editor.saving)
                                .dropdown_menu(move |mut menu, _, _| {
                                    for (name, protocol) in protocols {
                                        let settings = settings.clone();
                                        menu = menu.item(style::menu_item(name).checked(protocol == selected)
                                            .on_click(move |_, _, cx| {
                                                settings.update(cx, |this, cx| {
                                                    if let Some(editor) = &mut this.agent_editor {
                                                        editor.new_protocol = Some(protocol);
                                                    }
                                                    cx.notify();
                                                }).ok();
                                            }));
                                    }
                                    menu
                                }),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .items_start()
                    .child(label("Icon"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(preview)
                            .child(
                                Button::new("agent-icon-pick")
                                    .outline()
                                    .app_label(t("Choose picture"))
                                    .on_click(cx.listener(|this, _, window, cx| this.pick_agent_icon(window, cx))),
                            )
                            .when(has_custom, |this| {
                                this.child(
                                    Button::new("agent-icon-reset")
                                        .ghost()
                                        .app_label(t("Use its own"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(editor) = &mut this.agent_editor {
                                                editor.icon = IconChoice::Reset;
                                            }
                                            cx.notify();
                                        })),
                                )
                            }),
                    ),
            )
            .child(
                div().flex().items_start()
                    .child(label("Name"))
                    .child(div().flex_1().min_w_0().child(Input::new(&editor.name).text_size(TEXT))),
            )
            .child(
                div()
                    .flex()
                    .items_start()
                    .child(label("Executable"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(Input::new(&editor.path).text_size(TEXT).disabled(!editable))
                            .child(div().text_size(TEXT).text_color(theme.muted_foreground).child(if editable {
                                t("Leave empty to find it on the PATH.")
                            } else {
                                t("This agent's executable cannot be changed here.")
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_start()
                    .child(label("Arguments"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.input)
                                    .child(Textarea::new(&editor.args).text_size(TEXT).appearance(false).bordered(false)),
                            )
                            .child(
                                div()
                                    .text_size(TEXT)
                                    .text_color(theme.muted_foreground)
                                    .child(t("One per line, added after the agent's own arguments. New threads use them.")),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_start()
                    .child(label("Environment"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(theme.input)
                                    .when(!editable, |this| this.opacity(0.5))
                                    .child(
                                        Textarea::new(&editor.env)
                                            .text_size(TEXT)
                                            .appearance(false)
                                            .bordered(false)
                                            .disabled(!editable),
                                    ),
                            )
                            .child(div().text_size(TEXT).text_color(theme.muted_foreground).child(if editable {
                                t("One per line: NAME=value sets a value, stored in plain text on this machine; NAME alone passes that variable from your shell, read each time the agent starts. New threads use them.")
                            } else {
                                t("This agent's environment cannot be changed here.")
                            })),
                    ),
            )
            .when_some(editor.error.clone(), |this, err| this.child(Self::error_banner(err, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        // Tests what is saved: the executable and arguments a
                        // new thread would run with.
                        Button::new("agent-test")
                            .outline()
                            .app_label(if testing { t("Testing…") } else { t("Test connection") })
                            .disabled(testing || !installed || path_changed)
                            .on_click(cx.listener({
                                let id = agent.to_string();
                                move |this, _, _, cx| this.test_agent(id.clone(), cx)
                            })),
                    )
                    .when_some(cli.filter(|_| !path_changed), |this, path| {
                        // The CLI with the saved environment, in the terminal on
                        // the target device: to sign in, or see what it says.
                        let env: Vec<(String, String)> = editor
                            .original_env
                            .iter()
                            .filter(|(_, value)| !value.is_empty())
                            .map(|(name, value)| {
                                let v = if device.is_none() {
                                    agl::shellenv::expand(value)
                                } else {
                                    value.clone()
                                };
                                (name.clone(), v)
                            })
                            .collect();
                        let command = crate::terminal::shell_command_for(device.as_deref(), &path, &[], &env);
                        let term_device = device.clone();
                        this.child(
                            Button::new("agent-open-terminal")
                                .outline()
                                .app_icon(IconName::SquareTerminal)
                                .app_label(t("Open in terminal"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    window.close_dialog(cx);
                                    let command = command.clone();
                                    let machine = term_device.clone();
                                    this.agent_panel
                                        .update(cx, |_, cx| {
                                            cx.emit(crate::agent_panel::AgentPanelEvent::RunInTerminal {
                                                machine,
                                                command: Some(command),
                                            })
                                        })
                                        .ok();
                                })),
                        )
                    })
                    .when(editor.new_protocol.is_none() && editor.source.is_none() && editable, |this| {
                        this.child(
                            Button::new("agent-duplicate")
                                .outline()
                                .app_label(t("Duplicate agent"))
                                .disabled(editor.loading || editor.saving)
                                .on_click(cx.listener(|this, _, window, cx| this.duplicate_agent(window, cx))),
                        )
                    })
                    .when(!editor.is_draft() && !editor.builtin, |this| {
                        this.child(
                            Button::new("agent-delete")
                                .danger()
                                .outline()
                                .app_label(t("Delete"))
                                .disabled(editor.loading || editor.saving || editor.confirm_delete)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(editor) = &mut this.agent_editor {
                                        editor.confirm_delete = true;
                                    }
                                    cx.notify();
                                })),
                        )
                    })
                    .when(!editor.is_draft() && uninstall_command.is_some(), |this| {
                        this.child(
                            Button::new("agent-uninstall")
                                .danger()
                                .outline()
                                .app_label(t("Uninstall"))
                                .disabled(editor.loading || editor.saving || busy || confirm_uninstall)
                                .on_click(cx.listener({
                                    let id = agent.to_string();
                                    move |this, _, _, cx| {
                                        this.agent_uninstall = Some(id.clone());
                                        cx.notify();
                                    }
                                })),
                        )
                    })
                    .child(div().flex_1().min_w_0().child(test_line))
                    .child(
                        Button::new("agent-cancel")
                            .ghost()
                            .app_label(t("Cancel"))
                            .disabled(editor.saving)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.agent_editor = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("agent-save")
                            .primary()
                            .app_label(if editor.saving {
                                t("Saving…")
                            } else if editor.loading {
                                t("Loading…")
                            } else {
                                t("Save")
                            })
                            .disabled(editor.loading || editor.saving)
                            .on_click(cx.listener(|this, _, _, cx| this.save_agent(cx))),
                    ),
            )
            .when_some(uninstall_command.filter(|_| confirm_uninstall), |this, command| {
                this.child(
                    div().flex().items_center().gap_2()
                        .child(
                            div().flex_1().min_w_0().flex().flex_col().gap(px(2.))
                                .child(div().text_size(TEXT).child(t("Uninstall this agent from this computer? Its settings and sign-in are kept.")))
                                .child(div().text_size(TEXT).text_color(theme.muted_foreground).child(command.clone())),
                        )
                        .child(
                            Button::new("agent-uninstall-cancel")
                                .ghost()
                                .app_label(t("Cancel"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.agent_uninstall = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("agent-uninstall-confirm")
                                .danger()
                                .app_label(t("Uninstall"))
                                .disabled(busy)
                                .on_click(cx.listener({
                                    let id = agent.to_string();
                                    move |this, _, window, cx| {
                                        this.run_agent_operation(id.clone(), AgentOperationKind::Uninstall, command.clone(), window, cx);
                                    }
                                })),
                        ),
                )
            })
            .when_some(test_error, |this, error| {
                // Agents can print a lot: kept short and scrollable, in the
                // terminal's font, and selectable to copy.
                this.child(
                    div()
                        .id("agent-test-output")
                        .max_h(px(180.))
                        .overflow_y_scroll()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.danger.opacity(0.3))
                        .bg(theme.danger.opacity(0.06))
                        .font_family(theme.mono_font_family.clone())
                        .text_size(TEXT)
                        .text_color(theme.foreground.opacity(0.85))
                        .child(gpui_kit::base::SelectableText::new("agent-test-error", error)),
                )
            })
            .when(editor.confirm_delete, |this| {
                this.child(
                    div().flex().items_center().gap_2()
                        .child(div().flex_1().text_size(TEXT).child(t("Delete this agent configuration? Conversation history is kept.")))
                        .child(
                            Button::new("agent-delete-cancel")
                                .ghost()
                                .app_label(t("Cancel"))
                                .disabled(editor.saving)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(editor) = &mut this.agent_editor {
                                        editor.confirm_delete = false;
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("agent-delete-confirm")
                                .danger()
                                .app_label(t("Delete"))
                                .disabled(editor.saving)
                                .on_click(cx.listener(|this, _, _, cx| this.delete_agent(cx))),
                        ),
                )
            })
            .into_any_element()
    }

    /// Take the next keystroke, anywhere in the app, as the shortcut's
    /// new keys; Esc cancels. Nothing else sees keystrokes meanwhile.
    fn start_recording(&mut self, id: &'static str, cx: &mut Context<Self>) {
        if self.recording == Some(id) {
            self.stop_recording(cx);
            return;
        }
        self.recording = Some(id);
        let weak = cx.entity().downgrade();
        self._recorder = Some(cx.intercept_keystrokes(move |event, _, cx| {
            let Some(this) = weak.upgrade() else { return };
            let Some(id) = this.read(cx).recording else { return };
            cx.stop_propagation();
            let keystroke = &event.keystroke;
            let cancel = keystroke.key == "escape" && !keystroke.modifiers.modified();
            let keys = keymap::from_keystroke(keystroke);
            if !cancel && keys.is_none() {
                return; // Modifiers only, or a plain key: keep waiting.
            }
            // Not dropped here: this is that subscription's own callback.
            this.update(cx, |this, cx| {
                this.recording = None;
                cx.notify();
            });
            let weak = weak.clone();
            cx.defer(move |cx| {
                weak.update(cx, |this, _| this._recorder = None).ok();
            });
            if let Some(keys) = keys {
                keymap::set(id, Some(keys), cx);
            }
        }));
        cx.notify();
    }

    fn stop_recording(&mut self, cx: &mut Context<Self>) {
        if self.recording.take().is_some() {
            self._recorder = None;
            cx.notify();
        }
    }

    /// A shortcut's keys as a chip, like a key cap.
    fn key_chip(text: String, cx: &App) -> Div {
        let theme = cx.theme();
        div()
            .h(px(26.))
            .px_2()
            .flex()
            .items_center()
            .rounded_md()
            .border_1()
            .border_color(theme.border.opacity(0.0))
            .bg(theme.secondary)
            .text_size(TEXT)
            .text_color(theme.muted_foreground)
            .whitespace_nowrap()
            .child(text)
    }

    fn render_shortcuts(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let conflicts = keymap::conflicts(cx);
        let mut page = div().child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .child(Self::heading("Shortcuts", cx))
                .when(keymap::any_custom(cx), |this| {
                    this.child(
                        Button::new("reset-shortcuts")
                            .ghost()
                            .small()
                            .app_label(t("Reset all"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.stop_recording(cx);
                                keymap::reset_all(cx);
                                cx.notify();
                            })),
                    )
                }),
        );
        page = page.child(
            div()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(t("Click a shortcut, then press the new keys. Esc cancels.")),
        );
        for group in keymap::Group::ALL {
            let mut rows = div();
            for shortcut in keymap::SHORTCUTS.iter().filter(|s| s.group == group) {
                let id = shortcut.id;
                let recording = self.recording == Some(id);
                let conflict = conflicts.get(id).copied();
                let keys = keymap::keys(id, cx).iter().map(|k| keymap::display(k)).collect::<Vec<_>>().join(" / ");
                let chip = Self::key_chip(if recording { t("Press keys…").to_string() } else { keys }, cx)
                    .id(id)
                    .cursor_pointer()
                    .hover(|this| this.bg(theme.list_hover))
                    .when(recording, |this| this.border_color(theme.primary).text_color(theme.primary))
                    .when(conflict.is_some() && !recording, |this| this.text_color(theme.danger))
                    .on_click(cx.listener(move |this, _, _, cx| this.start_recording(id, cx)));
                let control = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(keymap::is_custom(id, cx) && !recording, |this| {
                        this.child(
                            Button::new(("reset-shortcut", keymap::SHORTCUTS.iter().position(|s| s.id == id).unwrap_or(0)))
                                .ghost()
                                .small()
                                .app_label(t("Reset"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.stop_recording(cx);
                                    keymap::set(id, None, cx);
                                    cx.notify();
                                })),
                        )
                    })
                    .child(chip)
                    .into_any_element();
                let hint = conflict.map(|other| tf("Also used by “{name}”", &[("name", t(other).to_string())]));
                rows = rows.child(Self::row(shortcut.label, hint, control, cx));
            }
            page = page.child(Self::subheading(group.label(), cx)).child(Self::card(rows, cx));
        }
        let mut fixed = div();
        for (keys, label) in FIXED_SHORTCUTS {
            fixed = fixed.child(Self::row(label, None, Self::key_chip(t(keys).to_string(), cx).into_any_element(), cx));
        }
        page.child(Self::subheading("Composer and model menu", cx))
            .child(Self::card(fixed, cx))
            .into_any_element()
    }

    fn render_about(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        // The updater runs in the released app only (Sparkle in the bundle,
        // or a release build on Windows and Linux).
        let update = cx
            .try_global::<crate::updater::AvailableUpdate>()
            .map(|update| update.0.clone());
        if update.is_some() && self._update_watch.is_none() {
            self._update_watch = Some(cx.observe_global::<crate::updater::AvailableUpdate>(|_, cx| cx.notify()));
        }
        let update_row: AnyElement = match update {
            Some(Some(version)) => Button::new("install-update")
                .primary()
                .small()
                .app_label(tf("Update to v{version}", &[("version", version)]))
                .on_click(|_, _, cx| crate::updater::check(cx))
                .into_any_element(),
            Some(None) => Button::new("check-updates")
                .outline()
                .small()
                .app_label(t("Check for Updates"))
                .on_click(|_, _, cx| crate::updater::check(cx))
                .into_any_element(),
            None => div()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(t("Automatic updates are available in the released app."))
                .into_any_element(),
        };
        // Windows and Linux install updates themselves: say how it goes.
        #[cfg(not(target_os = "macos"))]
        let update_row: AnyElement = {
            use crate::updater::{Activity, UpdateActivity};
            let activity = cx.try_global::<UpdateActivity>().map(|a| a.0.clone()).unwrap_or(Activity::Idle);
            if cx.has_global::<UpdateActivity>() && self._update_activity_watch.is_none() {
                self._update_activity_watch = Some(cx.observe_global::<UpdateActivity>(|_, cx| cx.notify()));
            }
            let (note, color): (Option<String>, Hsla) = match &activity {
                Activity::Checking => (Some(t("Checking for updates…").into()), theme.muted_foreground),
                Activity::UpToDate => (Some(t("CodeAny is up to date.").into()), theme.muted_foreground),
                Activity::Downloading => (Some(t("Downloading the update…").into()), theme.muted_foreground),
                Activity::Installing => (Some(t("Installing the update…").into()), theme.muted_foreground),
                Activity::Failed(error) => (Some(tf("The update failed: {error}", &[("error", error.clone())])), theme.danger),
                Activity::Idle => (None, theme.muted_foreground),
            };
            let working = matches!(activity, Activity::Checking | Activity::Downloading | Activity::Installing);
            div()
                .flex()
                .items_center()
                .gap_3()
                .when(!working, |this| this.child(update_row))
                .when_some(note, |this, note| this.child(div().text_size(TEXT).text_color(color).child(note)))
                .into_any_element()
        };
        let links = ABOUT_LINKS.iter().enumerate().map(|(ix, (label, url))| {
            let url = *url;
            div()
                .id(("about-link", ix))
                .px(px(14.))
                .py(px(11.))
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .text_size(TEXT)
                .cursor_pointer()
                .when(ix + 1 < ABOUT_LINKS.len(), |this| this.border_b_1().border_color(theme.border))
                .hover(|this| this.bg(theme.list_hover))
                .child(t(label))
                .child(Icon::new(IconName::ExternalLink).size(ICON).text_color(theme.muted_foreground))
                .on_click(move |_, _, cx| cx.open_url(url))
        });
        let pending_upgrade = cx
            .try_global::<crate::desktop_core::ServiceUpgradeStatus>()
            .and_then(|status| status.0.clone());
        if cx.has_global::<crate::desktop_core::ServiceUpgradeStatus>()
            && self._service_upgrade_watch.is_none()
        {
            self._service_upgrade_watch = Some(
                cx.observe_global::<crate::desktop_core::ServiceUpgradeStatus>(|_, cx| cx.notify()),
            );
        }
        let pending_upgrade_row: Option<AnyElement> = pending_upgrade.map(|pending| {
            let note = if pending.switching {
                tf(
                    "Switching background service to v{version}…",
                    &[("version", pending.target_version.clone())],
                )
            } else {
                tf(
                    "Updated to v{version}. The background service will switch automatically after active tasks finish.",
                    &[("version", pending.target_version.clone())],
                )
            };
            div()
                .mb(px(14.))
                .px(px(12.))
                .py(px(10.))
                .border_1()
                .border_color(theme.border)
                .rounded_lg()
                .bg(theme.secondary.opacity(0.4))
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(note),
                )
                .when(!pending.switching, |this| {
                    this.child(
                        Button::new("about-restart-service-now")
                            .outline()
                            .small()
                            .app_label(t("Restart Now"))
                            .on_click(|_, _, cx| crate::hub_view::restart_service_now(cx)),
                    )
                })
                .into_any_element()
        });
        div()
            .child(Self::heading("About", cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .child(img(logo()).size(px(52.)).rounded(px(12.)).flex_none())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(div().text_size(px(18.)).font_weight(FontWeight::BOLD).child("CodeAny"))
                            .child(
                                div()
                                    .text_size(TEXT)
                                    .text_color(theme.muted_foreground)
                                    .child(tf("Version {version}", &[("version", env!("CARGO_PKG_VERSION").to_string())])),
                            ),
                    ),
            )
            // A row, so the button keeps its own width.
            .child(div().mt(px(10.)).mb(px(14.)).flex().child(update_row))
            .when_some(pending_upgrade_row, |this, row| this.child(row))
            .child(
                div()
                    .mb(px(18.))
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("A local-first coding agent.")),
            )
            .child(
                // The same card as the other pages.
                div()
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .rounded_xl()
                    .bg(theme.secondary.opacity(0.35))
                    .children(links),
            )
            .into_any_element()
    }

    fn render_products(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let total = self.products.len();
        let rows = self.products.iter().enumerate().map(|(ix, product)| {
            let url = crate::products::product_link(product, "codeany-desktop");
            let icon: AnyElement = if let Some(path) = self.product_icons.get(&product.id) {
                img(path.clone())
                    .size(px(40.))
                    .rounded(px(10.))
                    .object_fit(ObjectFit::Cover)
                    .flex_none()
                    .into_any_element()
            } else {
                let initial = product
                    .name
                    .chars()
                    .next()
                    .unwrap_or('?')
                    .to_ascii_uppercase()
                    .to_string();
                div()
                    .size(px(40.))
                    .rounded(px(10.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(theme.primary.opacity(0.14))
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.primary)
                    .child(initial)
                    .into_any_element()
            };
            div()
                .id(("product-link", ix))
                .px(px(16.))
                .py(px(14.))
                .flex()
                .items_center()
                .gap(px(14.))
                .cursor_pointer()
                .when(ix + 1 < total, |this| {
                    this.border_b_1().border_color(theme.border.opacity(0.6))
                })
                .hover(|this| this.bg(theme.list_hover))
                .child(icon)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(TEXT)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(product.name.clone()),
                        )
                        .child(
                            div()
                                .text_size(TEXT)
                                .text_color(theme.muted_foreground)
                                .child(product.localized_summary().to_string()),
                        ),
                )
                .child(
                    Icon::new(IconName::SquareArrowOutUpRight)
                        .size(ICON)
                        .text_color(theme.muted_foreground)
                        .flex_none(),
                )
                .on_click(move |_, _, cx| cx.open_url(&url))
        });

        div()
            .child(Self::heading("More from Us", cx))
            .child(
                div()
                    .mb_3()
                    .text_size(TEXT)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(t("Our Other Apps")),
            )
            .child(
                div()
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .rounded_xl()
                    .bg(theme.secondary.opacity(0.35))
                    .children(rows),
            )
            .into_any_element()
    }
}

impl Render for Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        // Shrink with small windows rather than running off the bottom.
        let max_height = window.viewport_size().height - px(48.);
        // Each input submits on Enter, like clicking its button. (The dialog
        // would otherwise take Enter as "OK" and close the whole settings.)
        let on_enter = |input: &Entity<InputState>,
                        window: &mut Window,
                        cx: &mut Context<Self>,
                        submit: fn(&mut Self, &mut Window, &mut Context<Self>)| {
            cx.subscribe_in(input, window, move |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    submit(this, window, cx);
                }
            })
        };
        if self.name_input.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(t("Device name")));
            let sub = on_enter(&input, window, cx, |this, _, cx| this.save_rename(cx));
            self._input_subscriptions.push(sub);
            self.name_input = Some(input);
        }
        if self.auth_input.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder("codeany1.…"));
            let sub = on_enter(&input, window, cx, |this, _, cx| this.submit_connect(cx));
            self._input_subscriptions.push(sub);
            self.auth_input = Some(input);
        }
        let content = match self.section {
            Section::General => self.render_general(window, cx),
            Section::Appearance => self.render_appearance(window, cx),
            Section::Integrations => self.render_integrations(window, cx),
            Section::Automation => self.render_automation(window, cx),
            Section::Agents => self.render_agents(window, cx),
            Section::Tasks => self.render_tasks(window, cx),
            Section::Devices => self.render_devices(window, cx),
            Section::CloudAccount => self.render_cloud_account(cx),
            Section::Workspaces => self.render_workspaces(window, cx),
            Section::Shortcuts => self.render_shortcuts(cx),
            Section::About => self.render_about(cx),
            Section::Products => self.render_products(cx),
        };
        div()
            .w_full()
            .min_w_0()
            .h(px(HEIGHT))
            .max_h(max_height)
            .flex()
            // Its own text color: the window's root, which hosts dialogs, is
            // drawn before the window puts its workspace's theme in place, so
            // what it passes down may be another window's theme.
            .text_color(theme.foreground)
            // The dialog around it is bare, so this is the only frame.
            .rounded(theme.radius_lg)
            .border(FRAME_BORDER)
            .border_color(theme.border)
            .overflow_hidden()
            .bg(theme.background)
            .child(self.render_nav(cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        div()
                            .id("settings-content")
                            .size_full()
                            .overflow_y_scroll()
                            .px(CONTENT_PADDING)
                            .py_6()
                            .child(content),
                    )
                    .child(
                        div().absolute().top(px(14.)).right(px(14.)).child(
                            Button::new("close-settings")
                                .ghost()
                                .small()
                                .app_icon(IconName::X)
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                    ),
            )
    }
}

// ---- Devices -------------------------------------------------------------
//
// Two parts, like Termany's: this device (name, account, authorization code,
// what it shares) and every other device once, however it is reached:
// through the account, paired with an authorization code, or both (then end
// to end encrypted).

impl Settings {
    /// Keep the device list and sign-in state fresh while Devices is shown.
    fn watch_devices(&mut self, cx: &mut Context<Self>) {
        if self.section == Section::Devices {
            self.load_devices(cx);
        }
        self._devices_poll = Some(cx.spawn(async move |this, cx| {
            let mut tick = 0;
            loop {
                let state = device_call::<desktop_devices::State>("devices.state", json!({})).await;
                let Ok(showing) = this.update(cx, |this, cx| {
                    let showing = matches!(
                        this.section,
                        Section::General | Section::Devices | Section::CloudAccount | Section::Integrations
                    );
                    if !showing {
                        this._devices_poll = None;
                        return false;
                    }
                    match state {
                        Ok(state) => {
                            let previous = this.device_state.as_ref().and_then(|s| s.account.as_ref());
                            let signed_in = previous.is_none() && state.account.is_some();
                            if previous.map(|s| &s.device_id) != state.account.as_ref().map(|s| &s.device_id) {
                                this.script_copy = None;
                            }
                            this.device_state = Some(state);
                            if signed_in { this.after_account_change(cx); }
                        }
                        Err(err) => this.device_error = Some(err.to_string()),
                    }
                    if this.section == Section::Devices && tick > 0 && tick % 5 == 0 {
                        this.load_devices(cx);
                    }
                    cx.notify();
                    true
                }) else { break };
                if !showing { break; }
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                tick += 1;
            }
        }));
    }

    fn load_devices(&mut self, cx: &mut Context<Self>) {
        if self.loading_devices {
            return;
        }
        self.loading_devices = true;
        let need_latest = self.latest_server_version.is_none();
        cx.spawn(async move |this, cx| {
            let devices: Result<Vec<remote::Device>, String> =
                device_call("devices.list", json!({})).await.map_err(|e| remote::describe_error(&e));
            let latest: Option<String> = if need_latest {
                device_call::<Option<String>>("devices.latest_server_version", json!({})).await.ok().flatten()
            } else {
                None
            };
            this.update(cx, |this, cx| {
                this.loading_devices = false;
                if let Some(version) = latest {
                    this.latest_server_version = Some(version);
                }
                if let Ok(list) = &devices {
                    this.remote_updates.retain(|id, state| match state {
                        RemoteUpdateState::Restarting(target) | RemoteUpdateState::Scheduled(target) => {
                            !list.iter().any(|d| &d.id == id && d.version.as_deref() == Some(target.as_str()))
                        }
                        _ => true,
                    });
                }
                this.devices = Some(devices);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn update_remote_device(&mut self, id: String, cx: &mut Context<Self>) {
        if matches!(self.remote_updates.get(&id), Some(RemoteUpdateState::Updating)) {
            return;
        }
        self.remote_updates.insert(id.clone(), RemoteUpdateState::Updating);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = device_call::<crate::server_updater::UpdateOutcome>(
                "devices.update_remote",
                json!({ "id": id }),
            )
            .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(outcome) => match outcome.status.as_str() {
                        "up_to_date" => {
                            this.remote_updates.remove(&id);
                            this.load_devices(cx);
                        }
                        "restarting" => {
                            this.remote_updates.insert(id.clone(), RemoteUpdateState::Restarting(outcome.version));
                        }
                        _ => {
                            this.remote_updates.insert(id.clone(), RemoteUpdateState::Scheduled(outcome.version));
                        }
                    },
                    Err(err) => {
                        this.remote_updates.insert(id.clone(), RemoteUpdateState::Failed(remote::describe_error(&err)));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Run a device action, then refresh what depends on it.
    fn device_action(
        &mut self,
        action: impl std::future::Future<Output = anyhow::Result<()>> + 'static,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        self.device_error = None;
        self.confirm = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = action.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                if let Err(err) = result {
                    this.device_error = Some(remote::describe_error(&err));
                }
                this.after_account_change(cx);
            })
            .ok();
        })
        .detach();
    }

    fn after_account_change(&mut self, cx: &mut Context<Self>) {
        self.load_devices(cx);
        if self.section == Section::Integrations {
            self.load_connany_overview(cx);
            self.load_grok_bot_overview(cx);
        } else {
            self.connany.overview = None;
            self.grok_bot.overview = None;
        }
        if let Some(panel) = self.agent_panel.upgrade() {
            panel.update(cx, |panel, cx| panel.refresh_hosts(cx));
        }
        cx.notify();
    }

    fn sign_in_browser(&mut self, cx: &mut Context<Self>) {
        self.device_error = None;
        cx.spawn(async move |this, cx| {
            let started = device_call::<String>("devices.login", json!({})).await;
            this.update(cx, |this, cx| {
                match started {
                    Ok(url) => cx.open_url(&url),
                    Err(err) => this.device_error = Some(format!("{err:#}")),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }


    fn start_rename(&mut self, id: String, current: String, window: &mut Window, cx: &mut Context<Self>) {
        self.renaming = Some(id);
        if let Some(input) = self.name_input.clone() {
            input.update(cx, |input, cx| {
                input.set_value(current, window, cx);
                input.focus(window, cx);
            });
        }
        cx.notify();
    }

    fn save_rename(&mut self, cx: &mut Context<Self>) {
        let (Some(input), Some(id)) = (self.name_input.clone(), self.renaming.take()) else { return };
        let name = input.read(cx).value().trim().to_string();
        self.device_action(device_call("devices.rename", json!({ "id": id, "name": name })), cx);
    }

    fn refresh_now(&mut self, cx: &mut Context<Self>) {
        self.measuring = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = device_call::<()>("devices.measure", json!({})).await;
            this.update(cx, |this, cx| {
                this.measuring = false;
                if let Err(err) = result {
                    this.device_error = Some(format!("{err:#}"));
                }
                this.load_devices(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Copy a fresh authorization code, good for ten minutes; the row counts
    /// down meanwhile.
    fn copy_invite(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let code = device_call::<String>("devices.invite", json!({})).await;
            this.update(cx, |this, cx| match code {
                Ok(code) => this.copied_invite(code, cx),
                Err(err) => {
                    this.device_error = Some(err.to_string());
                    cx.notify();
                }
            }).ok();
        }).detach();
    }

    fn copied_invite(&mut self, code: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(code));
        self.copied = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(1500)).await;
            this.update(cx, |this, cx| {
                this.copied = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// A fresh authorization code as a QR code, in a dialog over Settings,
    /// for a phone to scan.
    fn show_invite_qr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let code = device_call::<String>("devices.invite", json!({})).await;
            this.update_in(cx, |this, window, cx| match code {
                Ok(code) => this.display_invite_qr(&code, window, cx),
                Err(err) => {
                    this.device_error = Some(err.to_string());
                    cx.notify();
                }
            }).ok();
        }).detach();
    }

    fn display_invite_qr(&mut self, code: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(image) = qr_image(code) else {
            self.device_error = Some(t("The authorization code is too long for a QR code.").into());
            cx.notify();
            return;
        };
        cx.notify();
        window.open_dialog(cx, move |dialog, _, cx| {
            let theme = cx.theme();
            dialog
                .w(px(360.))
                .title(t("Scan to connect"))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_3()
                        .child(
                            // Always dark on white: scanners need the contrast,
                            // in a dark theme too.
                            div()
                                .p_3()
                                .rounded_lg()
                                .bg(gpui_kit::white())
                                .child(img(image.clone()).size(px(240.)).object_fit(ObjectFit::Contain)),
                        )
                        .child(
                            div()
                                .text_size(TEXT)
                                .text_color(theme.muted_foreground)
                                .text_center()
                                .child(t("Scan it with the device that should connect, then accept its request here. The code works for 10 minutes and replaces the code copied before.")),
                        ),
                )
        });
        // A device that scanned it asks to connect: close the dialog, so its
        // request shows with the button to accept it.
        let asked = self.device_state.as_ref().map_or(0, |s| s.requests.len());
        cx.spawn_in(window, async move |this, cx| {
            let deadline = std::time::Instant::now() + peer::INVITE_TTL;
            while std::time::Instant::now() < deadline {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                let open = this.update_in(cx, |this, window, cx| {
                    if this.device_state.as_ref().is_some_and(|s| s.requests.len() > asked) {
                        window.close_dialog(cx);
                        false
                    } else {
                        this.section == Section::Devices
                    }
                });
                if !matches!(open, Ok(true)) { break; }
            }
        }).detach();
    }

    // ---- Connecting devices

    fn open_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_link(cx);
        self.link = Some(Link::Connect { contacting: false, offer: None, connected: false, error: None });
        if let Some(input) = self.auth_input.clone() {
            input.update(cx, |input, cx| {
                input.set_value("", window, cx);
                input.focus(window, cx);
            });
        }
        cx.notify();
    }

    /// Close the connect panel; giving up before the other side accepted
    /// stops trusting it.
    fn close_link(&mut self, cx: &mut Context<Self>) {
        if let Some(Link::Connect { offer: Some(offer), connected: false, .. }) = &self.link {
            self.device_action(device_call("devices.unpair", json!({ "key": offer.public_key })), cx);
        }
        self.link = None;
        self._link_poll = None;
        self.load_devices(cx);
        cx.notify();
    }

    fn submit_connect(&mut self, cx: &mut Context<Self>) {
        let Some(input) = self.auth_input.clone() else { return };
        let code = input.read(cx).value().trim().to_string();
        if code.is_empty() {
            if let Some(Link::Connect { error, .. }) = &mut self.link {
                *error = Some(t("Paste the authorization code from the other device.").into());
            }
            cx.notify();
            return;
        }
        self.start_pairing(device_call("devices.pair", json!({ "code": code })), cx);
    }

    fn start_pairing(
        &mut self,
        pairing: impl std::future::Future<Output = anyhow::Result<peer::Offer>> + 'static,
        cx: &mut Context<Self>,
    ) {
        self.link = Some(Link::Connect { contacting: true, offer: None, connected: false, error: None });
        cx.notify();
        self._link_poll = Some(cx.spawn(async move |this, cx| {
            let offer = pairing.await;
            let public_key = match offer {
                Ok(offer) => {
                    let key = offer.public_key.clone();
                    let alive = this.update(cx, |this, cx| {
                        this.link = Some(Link::Connect { contacting: false, offer: Some(offer), connected: false, error: None });
                        this.load_devices(cx);
                    });
                    if alive.is_err() {
                        return;
                    }
                    key
                }
                Err(err) => {
                    this.update(cx, |this, cx| {
                        this.link = Some(Link::Connect {
                            contacting: false,
                            offer: None,
                            connected: false,
                            error: Some(format!("{err:#}")),
                        });
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            // Wait for someone at the other device to accept.
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(2)).await;
                let key = public_key.clone();
                let done = device_call("devices.check", json!({ "key": key })).await.unwrap_or(false);
                let Ok(still_open) = this.update(cx, |this, cx| {
                    let Some(Link::Connect { offer: Some(offer), connected, .. }) = &mut this.link else { return false };
                    if offer.public_key != public_key {
                        return false;
                    }
                    if done {
                        *connected = true;
                        this.after_account_change(cx);
                    }
                    !done
                }) else {
                    break;
                };
                if !still_open {
                    break;
                }
            }
        }));
    }

    // ---- Rendering

    fn render_cloud_account(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self._devices_poll.is_none() {
            self.watch_devices(cx);
        }
        let theme = cx.theme().clone();
        let busy = self.busy;

        let mut page = div()
            .child(Self::heading("Cloud account", cx))
            .child(
                div()
                    .mt_1()
                    .mb_4()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Sign in once with your codeany.ai account for multi-device sync, Connectors, and Grok Bot.")),
            );

        let error = self.device_error.clone().or_else(|| match self.device_state.as_ref().map(|s| &s.login) {
            Some(remote::Login::Failed(err)) => Some(err.clone()),
            _ => None,
        });
        if let Some(error) = error {
            page = page.child(Self::error_banner(error, cx));
        }

        let Some(state) = self.device_state.clone() else {
            return page
                .child(Self::card(
                    div().py_3().text_size(TEXT).text_color(theme.muted_foreground).child(t("Loading…")),
                    cx,
                ))
                .into_any_element();
        };

        let status = state.account.clone();
        let pending_login = state.login == remote::Login::Pending;
        let online = status.as_ref().is_some_and(|s| s.host == remote::HostStatus::On);

        let (title, subtitle): (String, String) = match &status {
            Some(status) => (
                status.account.clone().unwrap_or_else(|| status.server.clone()),
                tf("Signed in · {server}", &[("server", status.server.clone())]),
            ),
            None if pending_login => (
                "codeany.ai".to_string(),
                t("Waiting for you to approve in the browser…").to_string(),
            ),
            None => (
                "codeany.ai".to_string(),
                t("Not signed in").to_string(),
            ),
        };

        let actions: AnyElement = match (&status, &self.confirm) {
            (Some(_), Some(Confirm::SignOut)) => div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(t("Sign out? Multi-device sync, Connectors, and Grok Bot will stop working until you sign in again.")),
                )
                .child(
                    Button::new("cloud-cancel-sign-out")
                        .ghost()
                        .app_label(t("Cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("cloud-confirm-sign-out")
                        .primary()
                        .app_label(t("Sign out"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.device_action(device_call("devices.sign_out", json!({})), cx)
                        })),
                )
                .into_any_element(),
            (Some(_), _) => Button::new("cloud-sign-out")
                .outline()
                .app_label(t("Sign out"))
                .disabled(busy)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.confirm = Some(Confirm::SignOut);
                    cx.notify();
                }))
                .into_any_element(),
            (None, _) if !ACCOUNTS => div().into_any_element(),
            (None, _) => div()
                .flex()
                .items_center()
                .gap_2()
                .when(pending_login, |this| {
                    this.child(
                        Button::new("cloud-cancel-sign-in")
                            .ghost()
                            .app_label(t("Cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.device_action(device_call("devices.cancel_login", json!({})), cx);
                            })),
                    )
                })
                .child(
                    Button::new("cloud-sign-in")
                        .primary()
                        .app_label(if pending_login { t("Open the browser again") } else { t("Sign in with codeany.ai") })
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.sign_in_browser(cx))),
                )
                .into_any_element(),
        };

        let account_row = div()
            .py_3p5()
            .flex()
            .items_center()
            .gap_3()
            .child(Self::status_dot(if status.is_some() && online {
                theme.success
            } else if status.is_some() {
                theme.primary
            } else {
                theme.muted_foreground.opacity(0.4)
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().text_size(TEXT).font_weight(FontWeight::SEMIBOLD).truncate().child(title))
                    .child(div().text_size(TEXT).text_color(theme.muted_foreground).truncate().child(subtitle)),
            )
            .child(actions);

        page = page.child(Self::card(account_row, cx));

        if let Some(remote::Status { host: remote::HostStatus::Failed(err), .. }) = &status {
            page = page.child(Self::error_banner(
                tf("Not reachable through the account: {err}", &[("err", err.to_string())]),
                cx,
            ));
        }

        let services = div()
            .child(Self::row(
                "Devices",
                Some(t("Sync devices and connect servers via script.").to_string()),
                Button::new("cloud-open-devices")
                    .small()
                    .outline()
                    .app_label(t("Open"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.select_section(Section::Devices, cx);
                    }))
                    .into_any_element(),
                cx,
            ))
            .child(Self::row(
                "Connectors",
                Some(t("Connect third-party services for your agents to use in chat.").to_string()),
                Button::new("cloud-open-connectors")
                    .small()
                    .outline()
                    .app_label(t("Open"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.connany.tab = integrations_pane::IntegrationTab::Connectors;
                        this.select_section(Section::Integrations, cx);
                    }))
                    .into_any_element(),
                cx,
            ))
            .child(Self::row(
                "Grok Bot",
                Some(t("Chat with Grok Bot or Cursor Automations via webhook relay.").to_string()),
                Button::new("cloud-open-grok")
                    .small()
                    .outline()
                    .app_label(t("Open"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_grok_bots(cx);
                    }))
                    .into_any_element(),
                cx,
            ));

        page.child(Self::subheading("Connected services", cx))
            .child(Self::card(services, cx))
            .into_any_element()
    }

    fn render_devices(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self._devices_poll.is_none() {
            self.watch_devices(cx);
        }
        let tab = self.device_tab;
        let mut page = div().child(Self::heading("Devices", cx)).child(self.render_device_tabs(cx));
        let error = self.device_error.clone().or_else(|| match self.device_state.as_ref().map(|s| &s.login) {
            Some(remote::Login::Failed(err)) => Some(err.clone()),
            _ => None,
        });
        if let Some(error) = error {
            page = page.child(Self::error_banner(error, cx));
        }
        // Devices asking to connect, on every tab: accepting is all it takes.
        for (ix, request) in self.device_state.iter().flat_map(|s| s.requests.iter().cloned()).enumerate() {
            page = page.child(self.render_request(ix, request, cx));
        }
        match tab {
            DeviceTab::Account => page.child(self.render_account_connection(window, cx)),
            DeviceTab::Ssh => page.child(self.render_ssh_servers(window, cx)),
            DeviceTab::Script => page.child(self.render_script_connection(cx)),
        }
        .into_any_element()
    }

    /// A device asking to connect: its name and the security code its
    /// screen shows too, to accept or decline.
    fn render_request(&self, ix: usize, request: desktop_devices::PairRequest, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let (decline, accept) = (request.public_key.clone(), request.public_key.clone());
        div()
            .mt_4()
            .p_3()
            .rounded_lg()
            .bg(theme.primary.opacity(0.08))
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .text_size(TEXT)
                    .child(div().font_weight(FontWeight::MEDIUM).child(tf("{name} asks to connect to this device", &[("name", request.name.clone())])))
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child(tf("Security code: {code} (the same on both screens)", &[("code", request.code.clone())])),
                    ),
            )
            .child(
                Button::new(("decline-request", ix))
                    .ghost()
                    .app_label(t("Decline"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.device_action(device_call("devices.decline", json!({ "key": decline })), cx);
                    })),
            )
            .child(
                Button::new(("accept-request", ix))
                    .primary()
                    .app_label(t("Accept"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.device_action(device_call("devices.accept", json!({ "key": accept })), cx);
                    })),
            )
    }

    /// A tab's first line: what it is for, and its one action.
    fn tab_toolbar(text: SharedString, action: impl Into<Option<Button>>, cx: &App) -> Div {
        div()
            .mt_2()
            .py_3()
            // As tall with a button as without, so the tabs line up.
            .min_h(px(56.))
            .flex()
            .items_center()
            .gap_2()
            .child(div().flex_1().min_w_0().text_size(TEXT).text_color(cx.theme().muted_foreground).child(text))
            .children(action.into())
    }

    /// The tab bar under the Devices heading.
    fn render_device_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        div()
            .flex()
            .items_end()
            .gap_5()
            .border_b_1()
            .border_color(theme.border)
            .children(DeviceTab::ALL.into_iter().map(|tab| {
                let selected = self.device_tab == tab;
                div()
                    .id(tab.label())
                    .pb_2()
                    // Over the bar's own rule, so the selected tab's line replaces it.
                    .mb(px(-1.))
                    .border_b_2()
                    .border_color(if selected { theme.primary } else { gpui_kit::transparent_black() })
                    .text_size(TEXT)
                    .font_weight(if selected { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                    .text_color(if selected { theme.foreground } else { theme.muted_foreground })
                    .cursor_pointer()
                    .when(!selected, |this| this.hover(|this| this.text_color(theme.foreground)))
                    .child(t(tab.label()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.device_tab = tab;
                        if matches!(tab, DeviceTab::Account | DeviceTab::Script) {
                            this.load_devices(cx);
                        } else if tab == DeviceTab::Ssh {
                            this.refresh_ssh_servers(cx);
                        }
                        cx.notify();
                    }))
            }))
    }

    fn error_banner(error: String, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .my_2()
            .p_3()
            .rounded_lg()
            .bg(theme.danger.opacity(0.08))
            .text_size(TEXT)
            .text_color(theme.danger)
            .child(error)
    }

    fn subheading(title: &'static str, cx: &App) -> Div {
        div()
            .mt_6()
            .mb_1()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .text_size(TEXT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(cx.theme().foreground)
                    .child(t(title)),
            )
    }

    /// Related rows grouped in a rounded card. Rows draw a rule under
    /// themselves; the card hides the last one against its own border.
    fn card(content: impl IntoElement, cx: &App) -> Div {
        let theme = cx.theme();
        div()
            .mt_2()
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .px(CARD_PADDING)
            .overflow_hidden()
            .child(div().mb(px(-1.)).child(content))
    }

    fn status_dot(color: Hsla) -> impl IntoElement {
        div().size(px(8.)).flex_none().rounded_full().bg(color)
    }

    fn render_account_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let measuring = self.measuring;
        let Some(state) = &self.device_state else {
            return Self::tab_toolbar(t("Loading…").into(), None, cx).into_any_element();
        };
        let status = state.account.clone();
        let pending_login = state.login == remote::Login::Pending;
        let me = self
            .devices
            .as_ref()
            .and_then(|d| d.as_ref().ok())
            .and_then(|d| d.iter().find(|d| d.is_self).cloned());
        let name = me.as_ref().map(|d| d.name.clone()).unwrap_or_else(remote::this_name);
        let self_id = me.as_ref().map(|d| d.id.clone()).unwrap_or_else(|| remote::SELF_ID.to_string());
        let online = status.as_ref().is_some_and(|s| s.host == remote::HostStatus::On);

        let mut card = div();
        let mut notes = div();

        // Name and account, with the one action on the account.
        let name_cell: AnyElement = if self.renaming.as_deref() == Some(self_id.as_str()) {
            self.rename_editor(cx)
        } else {
            let id = self_id.clone();
            let current = name.clone();
            div()
                .id("self-name")
                .flex()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .child(div().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(name.clone()))
                .child(Icon::new(IconName::Pencil).size(ICON).text_color(theme.muted_foreground))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.start_rename(id.clone(), current.clone(), window, cx)
                }))
                .into_any_element()
        };
        let account_text: Option<String> = match &status {
            Some(_) => Some(t("This device").into()),
            None if !ACCOUNTS => None,
            None if pending_login => Some(t("Waiting for you to approve in the browser…").into()),
            None => Some(t("Not signed in").into()),
        };
        let actions: AnyElement = match &status {
            Some(_) => div().into_any_element(),
            None if !ACCOUNTS => div().into_any_element(),
            None => Button::new("devices-go-cloud-account")
                .outline()
                .app_label(t("Go to Cloud account"))
                .on_click(cx.listener(|this, _, _, cx| this.show_cloud_account(cx)))
                .into_any_element(),
        };
        card = card.child(
            div()
                .py_3()
                .flex()
                .items_center()
                .gap_3()
                .border_b_1()
                .border_color(theme.border.opacity(0.6))
                .child(Self::status_dot(if online { theme.success } else { theme.muted_foreground.opacity(0.4) }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(name_cell)
                        .when_some(account_text, |this, text| {
                            this.child(div().text_size(TEXT).text_color(theme.muted_foreground).child(text))
                        }),
                )
                .child(actions),
        );
        if let Some(remote::Status { host: remote::HostStatus::Failed(err), .. }) = &status {
            notes = notes.child(Self::error_banner(tf("Not reachable through the account: {err}", &[("err", err.to_string())]), cx));
        }

        // The authorization code another device scans or pastes to connect
        // directly without signing in. A fresh code on every copy, good for ten minutes.
        let hint = match state.invite_left {
            Some(left) => tf(
                "Copied. Paste it into “Connect a device” on your other machine within {minutes} min.",
                &[("minutes", left.as_secs().div_ceil(60).max(1).to_string())],
            ),
            None => t("Scan the QR code or copy the code into “Connect a device” on another machine to pair without signing in; valid for 10 minutes.").to_string(),
        };
        card = card.child(Self::row(
            "Authorization code",
            Some(hint),
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    Button::new("invite-qr")
                        .outline()
                        .app_icon(crate::icons::qr_code())
                        .app_label(t("QR code"))
                        .on_click(cx.listener(|this, _, window, cx| this.show_invite_qr(window, cx))),
                )
                .child(
                    Button::new("copy-invite")
                        .outline()
                        .app_icon(if self.copied { IconName::Check } else { IconName::Copy })
                        .app_label(if self.copied { t("Copied") } else { t("Copy") })
                        .on_click(cx.listener(|this, _, _, cx| this.copy_invite(cx))),
                )
                .into_any_element(),
            cx,
        ));

        let other_devices: Option<Result<Vec<remote::Device>, String>> = self.devices.as_ref().map(|res| {
            res.as_ref()
                .map(|devices| {
                    let mut list: Vec<remote::Device> = devices
                        .iter()
                        .filter(|d| !d.is_self && !d.ssh)
                        .cloned()
                        .collect();
                    list.sort_by(|a, b| {
                        (!a.online(), a.name.to_lowercase()).cmp(&(!b.online(), b.name.to_lowercase()))
                    });
                    list
                })
                .map_err(Clone::clone)
        });
        let device_count = other_devices.as_ref().and_then(|res| res.as_ref().ok()).map_or(0, Vec::len);
        let devices_title = tf("Connected devices ({n})", &[("n", device_count.to_string())]);
        let devices_header = div()
            .mt_6()
            .mb_1()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .text_size(TEXT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(devices_title),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("refresh-devices")
                            .outline()
                            .app_icon(IconName::RefreshCw)
                            .app_label(if measuring { t("Measuring…") } else { t("Refresh") })
                            .disabled(measuring)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_now(cx))),
                    )
                    .child(
                        Button::new("connect-device")
                            .outline()
                            .app_icon(IconName::Plus)
                            .app_label(t("Connect a device"))
                            .disabled(self.link.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.open_connect(window, cx))),
                    ),
            );

        let devices_body: AnyElement = match other_devices {
            None => Self::card(
                div().py_3().text_size(TEXT).text_color(theme.muted_foreground).child(t("Loading…")),
                cx,
            )
            .into_any_element(),
            Some(Err(err)) => Self::error_banner(err, cx).into_any_element(),
            Some(Ok(devices)) => {
                if devices.is_empty() {
                    Self::card(
                        div()
                            .py_3()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(if ACCOUNTS {
                                t("No connected devices yet. Sign in with the same codeany.ai account on another device, or click Connect a device to pair with an authorization code.")
                            } else {
                                t("No other devices yet. Copy the authorization code on another machine, then use Connect a device here.")
                            }),
                        cx,
                    )
                    .into_any_element()
                } else {
                    Self::card(
                        div()
                            .flex()
                            .flex_col()
                            .children(devices.into_iter().enumerate().map(|(ix, device)| self.render_device(ix, device, cx))),
                        cx,
                    )
                    .into_any_element()
                }
            }
        };

        div()
            .child(Self::tab_toolbar(
                t("Sign in with the same codeany.ai account or pair with an authorization code to use agents across your devices.").into(),
                None,
                cx,
            ))
            .child(Self::card(card, cx))
            .child(notes)
            .child(devices_header)
            .when(self.link.is_some(), |this| this.child(div().mt_2().child(self.render_link(window, cx))))
            .child(devices_body)
            .into_any_element()
    }

    fn rename_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let input = self.name_input.clone();
        div()
            .flex()
            .items_center()
            .gap_2()
            .when_some(input, |this, input| this.child(div().w(px(200.)).child(Input::new(&input).text_size(TEXT))))
            .child(
                Button::new("save-name")
                    .primary()
                    .app_label(t("Save"))
                    .on_click(cx.listener(|this, _, _, cx| this.save_rename(cx))),
            )
            .child(
                Button::new("cancel-name")
                    .ghost()
                    .app_label(t("Cancel"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.renaming = None;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn render_link(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let close_label = match &self.link {
            Some(Link::Connect { connected: true, .. }) => t("Done"),
            _ => t("Cancel"),
        };
        let close = Button::new("close-link")
            .ghost()
            .app_label(close_label)
            .on_click(cx.listener(|this, _, _, cx| this.close_link(cx)));
        let mut panel = div()
            .my_2()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.4))
            .flex()
            .flex_col()
            .gap_3();
        let muted = |text: String| div().text_size(TEXT).text_color(theme.muted_foreground).child(text);
        match &self.link {
            Some(Link::Connect { contacting, offer, connected, error }) => {
                panel = panel.child(div().text_size(TEXT).font_weight(FontWeight::SEMIBOLD).child(t("Connect a device")));
                match (offer, connected) {
                    (Some(offer), true) => {
                        panel = panel.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_size(TEXT)
                                .child(Icon::new(IconName::CircleCheck).size(ICON).text_color(theme.success))
                                .child(tf("Connected to {name}. Its threads show up in the sidebar when it shares them.", &[("name", offer.name.clone())])),
                        );
                    }
                    (Some(offer), false) => {
                        panel = panel
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_size(TEXT)
                                    .child(Icon::new(IconName::LoaderCircle).size(ICON).text_color(theme.muted_foreground))
                                    .child(tf(
                                        "Asked {name} to connect. Waiting for someone there to accept in Settings → Devices…",
                                        &[("name", offer.name.clone())],
                                    )),
                            )
                            .child(muted(tf("Security code: {code} (the same on both screens)", &[("code", offer.code.clone())])));
                    }
                    (None, _) if *contacting => {
                        panel = panel.child(muted(t("Contacting the other device…").into()));
                    }
                    (None, _) => {
                        let input = self.auth_input.clone();
                        panel = panel
                            .child(muted(
                                t("Paste the other device's authorization code (Settings → Devices on that machine).").into(),
                            ))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .when_some(input, |this, input| {
                                        this.child(div().flex_1().child(Input::new(&input).text_size(TEXT)))
                                    })
                                    .child(
                                        Button::new("submit-connect")
                                            .primary()
                                            .app_label(t("Next"))
                                            .on_click(cx.listener(|this, _, _, cx| this.submit_connect(cx))),
                                    ),
                            );
                    }
                }
                if let Some(error) = error {
                    panel = panel.child(div().text_size(TEXT).text_color(theme.danger).child(error.clone()));
                }
            }
            None => {}
        }
        panel.child(div().flex().justify_end().child(close)).into_any_element()
    }

    fn render_device(&self, ix: usize, device: remote::Device, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let busy = self.busy;
        let paired = device.paired();
        let pending = device.pending();

        let name_cell: AnyElement = if self.renaming.as_deref() == Some(device.id.as_str()) {
            self.rename_editor(cx)
        } else {
            let id = device.id.clone();
            let current = device.name.clone();
            div()
                .id(("device-name", ix))
                .flex()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .child(div().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(device.name.clone()))
                .child(Icon::new(IconName::Pencil).size(ICON).text_color(theme.muted_foreground.opacity(0.6)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.start_rename(id.clone(), current.clone(), window, cx)
                }))
                .into_any_element()
        };

        // How it is doing. The app is named only when it is not CodeAny (a
        // Termany in the same account); how it is reached shows in the
        // encryption badge and the round trips.
        let mut detail: Vec<String> = Vec::new();
        match device.app.as_deref() {
            None | Some("codeany") => {}
            Some("termany") => detail.push("Termany".into()),
            Some(other) => detail.push(other.into()),
        }
        if pending {
            detail.push(t("waiting for it to accept").into());
        } else if device.requires_pairing {
            detail.push(t("only accepts end-to-end encrypted devices").into());
        } else if !device.online() {
            detail.push(match device.last_seen_at {
                Some(_) if device.via_account => t("offline").into(),
                _ if !device.via_account => t("not reachable on this network").into(),
                _ => t("offline").into(),
            });
        } else if device.shares {
            detail.push(t("shares agents and threads").into());
        } else {
            detail.push(t("not sharing").into());
        }
        if let Some(version) = &device.version {
            detail.push(format!("v{version}"));
        } else if device.online()
            && device.shares
            && !device.ssh
            && !device.self_update
            && !crate::desktop_core::client::supports_bots(&device.id)
        {
            detail.push(t("older version — update on server").into());
        }

        // Both ways to it, as round trips: LAN 3 ms · Cloud 180 ms.
        // A device of the account that is not paired shows its direct way
        // only while it answers there: most are on another network.
        let mut routes = Vec::new();
        if !pending && (paired || device.direct_ok()) {
            let direct = device.direct.as_ref();
            let network = direct
                .and_then(|d| d.endpoint.as_ref())
                .map(|e| e.kind.label())
                .unwrap_or(t("Direct"));
            routes.push((
                match direct.and_then(|d| d.rtt_ms) {
                    Some(ms) => format!("{network} {ms} ms"),
                    None => format!("{network} —"),
                },
                device.uses_direct(),
            ));
        }
        if device.via_account && device.account_online {
            let direct_in_use = device.uses_direct();
            routes.push((
                match device.relay_rtt {
                    Some(ms) => tf("Cloud {ms} ms", &[("ms", ms.to_string())]),
                    None => t("Cloud —").into(),
                },
                !direct_in_use,
            ));
        }
        let direct_note = device
            .direct
            .as_ref()
            .filter(|d| paired && d.rtt_ms.is_none())
            .and_then(|d| d.note.clone());

        let confirm = self.confirm.clone();
        let peer_key = device.peer.as_ref().map(|p| p.public_key.clone());
        let (actions, confirmation) = match (&confirm, &peer_key) {
            (Some(Confirm::Unpair(key)), Some(mine)) if key == mine => {
                let key = key.clone();
                let question = if device.via_account {
                    tf("Turn off end-to-end encryption with {name}? It stays reachable through the account.", &[("name", device.name.clone())])
                } else {
                    tf("Remove {name}? It can no longer reach this device, nor this device it.", &[("name", device.name.clone())])
                };
                let confirmation = self.confirm_row(
                    ix,
                    question,
                    cx.listener(move |this, _, _, cx| {
                        this.device_action(device_call("devices.unpair", json!({ "key": key })), cx);
                    }),
                    cx,
                );
                (None, Some(confirmation))
            }
            (Some(Confirm::Revoke(id)), _) if *id == device.id => {
                let id = id.clone();
                let confirmation = self.confirm_row(
                    ix,
                    tf("Remove {name} from the account? It has to sign in again to come back.", &[("name", device.name.clone())]),
                    cx.listener(move |this, _, _, cx| this.device_action(device_call("devices.revoke", json!({ "id": id })), cx)),
                    cx,
                );
                (None, Some(confirmation))
            }
            _ => {
                let mut row = div().flex().items_center().gap_1();
                if let Some(key) = peer_key.clone().filter(|_| !device.via_account || pending) {
                    row = row.child(
                        Button::new(("remove-peer", ix))
                            .ghost()
                            .app_label(if pending { t("Cancel") } else { t("Remove") })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if pending {
                                    this.device_action(device_call("devices.unpair", json!({ "key": key })), cx);
                                } else {
                                    this.confirm = Some(Confirm::Unpair(key.clone()));
                                    cx.notify();
                                }
                            })),
                    );
                }
                if device.via_account {
                    let id = device.id.clone();
                    row = row.child(
                        Button::new(("revoke-device", ix))
                            .ghost()
                            .app_icon(IconName::Trash)
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm = Some(Confirm::Revoke(id.clone()));
                                cx.notify();
                            })),
                    );
                }
                (Some(row), None)
            }
        };

        let update_state = self.remote_updates.get(&device.id).cloned();
        let target_version = self.latest_server_version.as_deref().unwrap_or(env!("CARGO_PKG_VERSION"));
        let update_available = device.online()
            && device.shares
            && !device.ssh
            && device.self_update
            && device
                .version
                .as_deref()
                .is_some_and(|v| crate::server_updater::newer(target_version, v));
        let mut update_error: Option<String> = None;
        let remote_update: Option<AnyElement> = match update_state {
            Some(RemoteUpdateState::Updating) => Some(
                Button::new(("update-device", ix))
                    .outline()
                    .disabled(true)
                    .app_label(t("Updating…"))
                    .into_any_element(),
            ),
            Some(RemoteUpdateState::Restarting(version)) => Some(
                div()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(tf("Restarting to v{version}…", &[("version", version)]))
                    .into_any_element(),
            ),
            Some(RemoteUpdateState::Scheduled(version)) => Some(
                div()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(tf("Will update to v{version} when idle", &[("version", version)]))
                    .into_any_element(),
            ),
            Some(RemoteUpdateState::Failed(err)) => {
                update_error = Some(err);
                let id = device.id.clone();
                Some(
                    Button::new(("update-device", ix))
                        .outline()
                        .app_icon(IconName::RefreshCw)
                        .app_label(t("Retry update"))
                        .on_click(cx.listener(move |this, _, _, cx| this.update_remote_device(id.clone(), cx)))
                        .into_any_element(),
                )
            }
            None if update_available => {
                let id = device.id.clone();
                Some(
                    Button::new(("update-device", ix))
                        .outline()
                        .app_icon(IconName::RefreshCw)
                        .app_label(tf("Update to v{version}", &[("version", target_version.to_string())]))
                        .on_click(cx.listener(move |this, _, _, cx| this.update_remote_device(id.clone(), cx)))
                        .into_any_element(),
                )
            }
            None => None,
        };

        let dot = if device.online() {
            theme.success
        } else if pending {
            theme.warning
        } else {
            theme.muted_foreground.opacity(0.4)
        };
        div()
            .py_3()
            .flex()
            .flex_col()
            .gap_1()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(Self::status_dot(dot))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(name_cell)
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .text_size(TEXT)
                                    .text_color(theme.muted_foreground)
                                    .child(detail.join(" · "))
                                    .children(routes.into_iter().map(|(label, used)| {
                                        div()
                                            .px_1p5()
                                            .rounded_md()
                                            .when(used, |this| this.bg(theme.secondary).text_color(theme.foreground))
                                            .child(label)
                                    })),
                            )
                            .when_some(direct_note, |this, note| {
                                this.child(
                                    div()
                                        .text_size(TEXT)
                                        .text_color(theme.muted_foreground.opacity(0.8))
                                        .child(direct_hint(&note)),
                                )
                            })
                            .when_some(update_error, |this, err| {
                                this.child(
                                    div()
                                        .text_size(TEXT)
                                        .text_color(theme.danger)
                                        .child(tf("The update failed: {error}", &[("error", err)])),
                                )
                            }),
                    )
                    .when_some(remote_update, |this, btn| this.child(btn))
                    .when_some(actions, |this, actions| this.child(actions)),
            )
            .when_some(confirmation, |this, confirmation| this.child(confirmation))
            .into_any_element()
    }

    fn confirm_row(
        &self,
        ix: usize,
        question: String,
        on_confirm: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .pt_2()
            .child(div().text_size(TEXT).text_color(cx.theme().muted_foreground).child(question))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new(("confirm-cancel", ix))
                            .ghost()
                            .app_label(t("Cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("confirm-ok", ix))
                            .primary()
                            .app_label(t("Confirm"))
                            .on_click(on_confirm),
                    ),
            )
    }
}

/// Why a paired device does not answer directly, in plain words.
fn direct_hint(note: &str) -> String {
    let note_lower = note.to_lowercase();
    if note_lower.contains("blocked") || note_lower.contains("permission") {
        t("Not reachable on this network: on macOS allow CodeAny in System Settings → Privacy & Security → Local Network, on both machines.").into()
    } else if note_lower.contains("timed out") {
        t("No answer on this network: guest or office Wi-Fi may keep devices apart, or a VPN takes the LAN traffic. Tailscale works around both.").into()
    } else if note_lower.contains("refused") {
        t("Found it, but the connection was refused: its CodeAny may be closed, outdated, or blocked by a firewall.").into()
    } else if note_lower.contains("no address") {
        t("It has no LAN or Tailscale address to reach it at.").into()
    } else {
        tf("Not reachable directly: {note}", &[("note", note.to_string())])
    }
}

/// What a bare `NAME` line is stored as.
fn shell_ref(name: &str) -> String {
    format!("${{{name}}}")
}

/// The editor's text for saved variables: a bare name for one taken from
/// the shell.
fn env_text(env: &[(String, String)]) -> String {
    env.iter()
        .map(|(k, v)| if *v == shell_ref(k) { k.clone() } else { format!("{k}={v}") })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `NAME=value` or `NAME` lines (blank lines and `#` comments skipped),
/// sorted by name.
fn parse_env(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut env = std::collections::BTreeMap::new();
    for (ix, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let valid = |name: &str| {
            name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        };
        match line.split_once('=') {
            Some((name, value)) if valid(name.trim()) => {
                let value = value.trim();
                // Quotes as a shell would write them.
                let value = value
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                    .unwrap_or(value);
                env.insert(name.trim().to_string(), value.to_string());
            }
            // A bare name: its value from the user's shell, at each launch
            // (agl expands `${NAME}`).
            None if valid(line) => {
                env.insert(line.to_string(), shell_ref(line));
            }
            _ => return Err(tf("Environment line {n}: expected NAME=value.", &[("n", (ix + 1).to_string())])),
        }
    }
    Ok(env.into_iter().collect())
}

#[cfg(test)]
mod env_tests {
    #[test]
    fn parses_env_lines() {
        let env = super::parse_env("# key\nB=2\nexport A=\"x y\"\n\nC='z'\nD=a=b").unwrap();
        assert_eq!(
            env,
            vec![
                ("A".into(), "x y".into()),
                ("B".into(), "2".into()),
                ("C".into(), "z".into()),
                ("D".into(), "a=b".into())
            ]
        );
        assert!(super::parse_env("1BAD=x").is_err());
        assert_eq!(super::parse_env("MY_KEY").unwrap(), vec![("MY_KEY".into(), "${MY_KEY}".into())]);
        let saved = super::parse_env("MY_KEY\nB=2").unwrap();
        assert_eq!(super::env_text(&saved), "B=2\nMY_KEY");
        assert!(super::parse_env("1BAD").is_err());
        assert_eq!(super::parse_env("EMPTY=").unwrap(), vec![("EMPTY".into(), String::new())]);
    }
}

/// `text` as a QR code image (dark modules on white, with a quiet zone).
pub(crate) fn qr_image(text: &str) -> Option<Arc<Image>> {
    use qrcode::{EcLevel, QrCode, render::svg};
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::L).ok()?;
    let svg = code
        .render::<svg::Color>()
        .min_dimensions(480, 480)
        .dark_color(svg::Color("#000000"))
        .light_color(svg::Color("#ffffff"))
        .build();
    Some(Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes())))
}

#[cfg(test)]
mod qr_tests {
    #[test]
    fn a_long_authorization_code_fits_a_qr_code() {
        // Several endpoints make the code long; it must still render.
        let code = format!("codeany1.{}", "A".repeat(1500));
        assert!(super::qr_image(&code).is_some());
    }
}
