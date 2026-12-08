//! Settings → Multi-device sync → Integrations:
//! - Top tab bar (starting with `Connectors`).
//! - Inside `Connectors`: requires signing in with `codeany.ai` to enable
//!   cloud Connectors (never exposes the underlying provider name to users).
//! - Once connected, displays a 2-column connector card grid with category
//!   pills, status filter dropdown, brand SVG avatars, and inline expandable
//!   connected-account rows inside each card.

use std::collections::HashSet;

use super::*;
use crate::connany::{ConnectionInfo, ConnectorInfo, Overview, PublicConfig};
use crate::fastclaw::{
    Overview as FastClawOverview, PublicConfig as FastClawPublicConfig, RemoteAgent as FastClawAgent,
};
use crate::grok_bot::{
    AuthMode as GrokAuthMode, Overview as GrokBotOverview, PublicBotEntry as GrokBotEntry,
    PublicConfig as GrokBotPublicConfig,
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum IntegrationTab {
    #[default]
    Connectors,
    CloudAgents,
    GrokBot,
    ImChannels,
}

impl IntegrationTab {
    const ALL: [IntegrationTab; 4] = [
        IntegrationTab::Connectors,
        IntegrationTab::CloudAgents,
        IntegrationTab::GrokBot,
        IntegrationTab::ImChannels,
    ];

    fn label(self) -> &'static str {
        match self {
            IntegrationTab::Connectors => "Connectors",
            IntegrationTab::CloudAgents => "Cloud Agent",
            IntegrationTab::GrokBot => "Grok Bot",
            IntegrationTab::ImChannels => "IM Channels",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum CloudAgentFilter {
    #[default]
    All,
    Imported,
    NotImported,
}

impl CloudAgentFilter {
    const ALL: [CloudAgentFilter; 3] = [
        CloudAgentFilter::All,
        CloudAgentFilter::Imported,
        CloudAgentFilter::NotImported,
    ];

    fn label(self) -> &'static str {
        match self {
            CloudAgentFilter::All => "All",
            CloudAgentFilter::Imported => "Imported",
            CloudAgentFilter::NotImported => "Not imported",
        }
    }
}

#[derive(Default)]
pub(super) struct CloudAgentState {
    pub(super) overview: Option<FastClawOverview>,
    pub(super) loading: bool,
    pub(super) saving: bool,
    pub(super) importing: bool,
    pub(super) editing_config: bool,
    pub(super) confirm_remove: bool,
    pub(super) filter: CloudAgentFilter,
    pub(super) error: Option<String>,
    pub(super) status_note: Option<String>,
    pub(super) base_url_input: Option<Entity<InputState>>,
    pub(super) api_key_input: Option<Entity<InputState>>,
    pub(super) _input_subs: Vec<Subscription>,
}

impl CloudAgentState {
    pub(super) fn reset_for_device(&mut self) {
        self.overview = None;
        self.loading = false;
        self.saving = false;
        self.importing = false;
        self.editing_config = false;
        self.confirm_remove = false;
        self.error = None;
        self.status_note = None;
        self.base_url_input = None;
        self.api_key_input = None;
        self._input_subs.clear();
    }
}

#[derive(Default)]
pub(super) struct GrokBotState {
    pub(super) overview: Option<GrokBotOverview>,
    pub(super) loading: bool,
    pub(super) saving: bool,
    /// `Some("")` = adding a new bot, `Some(id)` = editing bot `id`, `None` = form hidden.
    pub(super) editing_id: Option<String>,
    pub(super) editing_secret_hint: String,
    pub(super) auth_mode: GrokAuthMode,
    pub(super) confirm_delete: Option<String>,
    pub(super) error: Option<String>,
    pub(super) status_note: Option<String>,
    pub(super) prompt_copied_seq: u64,
    pub(super) prompt_copied: bool,
    pub(super) name_input: Option<Entity<InputState>>,
    pub(super) desc_input: Option<Entity<InputState>>,
    pub(super) url_input: Option<Entity<InputState>>,
    pub(super) secret_input: Option<Entity<InputState>>,
    pub(super) _input_subs: Vec<Subscription>,
}

impl GrokBotState {
    pub(super) fn reset_for_device(&mut self) {
        self.overview = None;
        self.loading = false;
        self.saving = false;
        self.editing_id = None;
        self.editing_secret_hint.clear();
        self.auth_mode = GrokAuthMode::Bearer;
        self.confirm_delete = None;
        self.error = None;
        self.status_note = None;
        self.prompt_copied = false;
        self.clear_inputs();
    }

    pub(super) fn clear_inputs(&mut self) {
        self.name_input = None;
        self.desc_input = None;
        self.url_input = None;
        self.secret_input = None;
        self._input_subs.clear();
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ConnectorStatusFilter {
    #[default]
    All,
    Connected,
    Disconnected,
}

impl ConnectorStatusFilter {
    const ALL: [ConnectorStatusFilter; 3] = [
        ConnectorStatusFilter::All,
        ConnectorStatusFilter::Connected,
        ConnectorStatusFilter::Disconnected,
    ];

    fn label(self) -> &'static str {
        match self {
            ConnectorStatusFilter::All => "All statuses",
            ConnectorStatusFilter::Connected => "Connected",
            ConnectorStatusFilter::Disconnected => "Not connected",
        }
    }
}

pub(super) struct ConnanyState {
    pub(super) tab: IntegrationTab,
    pub(super) overview: Option<Overview>,
    pub(super) selected_category: Option<String>,
    pub(super) status_filter: ConnectorStatusFilter,
    pub(super) expanded_connections: HashSet<String>,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
    pub(super) confirm_disconnect: Option<String>,
    pub(super) connecting: Option<String>,
    pub(super) status_note: Option<String>,
    pub(super) _wait_task: Option<Task<()>>,
}

impl Default for ConnanyState {
    fn default() -> Self {
        Self {
            tab: IntegrationTab::Connectors,
            overview: None,
            selected_category: None,
            status_filter: ConnectorStatusFilter::All,
            expanded_connections: HashSet::new(),
            loading: false,
            error: None,
            confirm_disconnect: None,
            connecting: None,
            status_note: None,
            _wait_task: None,
        }
    }
}

const FASTCLAW_DEFAULT_BASE_URL: &str = "https://cloud.fastclaw.ai";
const FASTCLAW_APIKEYS_URL: &str = "https://cloud.fastclaw.ai/console/apikeys/";

fn with_device(mut params: serde_json::Value, device: &Option<String>) -> serde_json::Value {
    if let Some(d) = device.as_deref().filter(|s| !s.is_empty()) {
        params["device"] = json!(d);
    }
    params
}

/// Render a connector's brand SVG inside a rounded icon tile.
pub(crate) fn render_connector_avatar(
    name: &str,
    title: &str,
    tile_size: Pixels,
    icon_size: Pixels,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let dark = theme.is_dark();
    let inner: AnyElement = if let Some(image) = crate::connany::icon_image(name, dark) {
        img(image)
            .size(icon_size)
            .object_fit(ObjectFit::Contain)
            .into_any_element()
    } else {
        let initial = title
            .chars()
            .next()
            .or_else(|| name.chars().next())
            .unwrap_or('?')
            .to_ascii_uppercase()
            .to_string();
        div()
            .text_size(TEXT)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.muted_foreground)
            .child(initial)
            .into_any_element()
    };
    div()
        .size(tile_size)
        .rounded(px(10.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .child(inner)
        .into_any_element()
}

impl Settings {
    pub(super) fn on_integration_device_changed(&mut self, cx: &mut Context<Self>) {
        let tab = self.connany.tab;
        self.connany = ConnanyState { tab, ..Default::default() };
        self.fastclaw.reset_for_device();
        self.grok_bot.reset_for_device();
        self.imc.reset_for_device();
        self.load_connany_overview(cx);
        self.load_fastclaw_overview(cx);
        self.load_grok_bot_overview(cx);
        self.load_imc_overview(cx);
    }

    pub(super) fn load_connany_overview(&mut self, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.connany.loading = true;
        self.connany.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = device_call::<Overview>("connectors.overview", with_device(json!({}), &target)).await;
            let fallback_cfg = if result.is_err() {
                device_call::<PublicConfig>("connectors.config", with_device(json!({}), &target)).await.ok()
            } else {
                None
            };
            let icons_to_fetch: Vec<(String, String)> = result
                .as_ref()
                .map(|o| {
                    o.connectors
                        .iter()
                        .filter(|c| !c.avatar_url.is_empty())
                        .map(|c| (c.name.clone(), c.avatar_url.clone()))
                        .collect()
                })
                .unwrap_or_default();
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                this.connany.loading = false;
                match result {
                    Ok(overview) => {
                        this.connany.overview = Some(overview);
                        this.connany.error = None;
                    }
                    Err(err) => {
                        if let Some(cfg) = fallback_cfg {
                            this.connany.overview = Some(Overview {
                                config: cfg,
                                connected: false,
                                categories: Vec::new(),
                                connectors: Vec::new(),
                                connections: Vec::new(),
                            });
                        }
                        this.connany.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();

            // Fetch any missing connector SVG icons in the background, then redraw.
            if !icons_to_fetch.is_empty() {
                let handle = crate::agl_bridge::runtime().spawn(crate::connany::fetch_missing_icons(icons_to_fetch));
                if let Ok(fetched) = handle.await
                    && fetched > 0
                {
                    this.update(cx, |_, cx| cx.notify()).ok();
                }
            }
        })
        .detach();
    }

    fn toggle_connany_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.connany.error = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<PublicConfig>(
                "connectors.set_enabled",
                with_device(json!({ "enabled": enabled }), &target),
            )
            .await;
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                match result {
                    Ok(cfg) => {
                        if let Some(overview) = &mut this.connany.overview {
                            overview.config = cfg;
                        }
                        if enabled {
                            this.load_connany_overview(cx);
                        } else {
                            cx.notify();
                        }
                    }
                    Err(err) => {
                        this.connany.error = Some(format!("{err:#}"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn start_connector_auth(
        &mut self,
        connector: String,
        connection_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let target = self.integration_device.clone();
        self.connany.connecting = Some(connector.clone());
        self.connany.error = None;
        self.connany.status_note = Some(tf(
            "Opening browser to authorize {name}…",
            &[("name", crate::connany::pretty_connector_title(&connector))],
        ));
        cx.notify();

        let task = cx.spawn(async move |this, cx| {
            let mut params = json!({ "connector": connector });
            if let Some(cid) = connection_id {
                params["connection_id"] = json!(cid);
            }
            let session =
                device_call::<serde_json::Value>("connectors.connect", with_device(params, &target)).await;
            let (session_id, conn_name, title, url) = match session {
                Ok(val) => {
                    let sid = val["session_id"].as_str().unwrap_or("").to_string();
                    let name = val["connector"].as_str().unwrap_or(&connector).to_string();
                    let title = val["title"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| crate::connany::pretty_connector_title(&name));
                    let url = val["connect_url"].as_str().unwrap_or("").to_string();
                    (sid, name, title, url)
                }
                Err(err) => {
                    this.update(cx, |this, cx| {
                        if this.integration_device == target {
                            this.connany.connecting = None;
                            this.connany.status_note = None;
                            this.connany.error = Some(format!("{err:#}"));
                            cx.notify();
                        }
                    })
                    .ok();
                    return;
                }
            };
            if url.is_empty() || session_id.is_empty() {
                this.update(cx, |this, cx| {
                    if this.integration_device == target {
                        this.connany.connecting = None;
                        this.connany.status_note = None;
                        this.connany.error = Some(t("Could not get an authorization link.").into());
                        cx.notify();
                    }
                })
                .ok();
                return;
            }
            this.update(cx, |this, cx| {
                if this.integration_device == target {
                    cx.open_url(&url);
                    this.connany.status_note = Some(tf(
                        "Waiting for {name} authorization in your browser…",
                        &[("name", title.clone())],
                    ));
                    cx.notify();
                }
            })
            .ok();

            for _ in 0..8 {
                let waited = device_call::<serde_json::Value>(
                    "connectors.wait",
                    with_device(
                        json!({ "session_id": session_id, "connector": conn_name, "timeout_secs": 40 }),
                        &target,
                    ),
                )
                .await;
                match waited {
                    Ok(res) => match res["status"].as_str().unwrap_or("") {
                        "connected" => {
                            this.update(cx, |this, cx| {
                                if this.integration_device == target {
                                    this.connany.connecting = None;
                                    this.connany.status_note = Some(tf("{name} connected.", &[("name", title.clone())]));
                                    this.load_connany_overview(cx);
                                }
                            })
                            .ok();
                            return;
                        }
                        "failed" | "expired" => {
                            let msg = res["next_step"]
                                .as_str()
                                .unwrap_or("Authorization did not complete.")
                                .to_string();
                            this.update(cx, |this, cx| {
                                if this.integration_device == target {
                                    this.connany.connecting = None;
                                    this.connany.status_note = None;
                                    this.connany.error = Some(msg);
                                    cx.notify();
                                }
                            })
                            .ok();
                            return;
                        }
                        _ => continue,
                    },
                    Err(err) => {
                        this.update(cx, |this, cx| {
                            if this.integration_device == target {
                                this.connany.connecting = None;
                                this.connany.status_note = None;
                                this.connany.error = Some(format!("{err:#}"));
                                cx.notify();
                            }
                        })
                        .ok();
                        return;
                    }
                }
            }
            this.update(cx, |this, cx| {
                if this.integration_device == target {
                    this.connany.connecting = None;
                    this.connany.status_note = None;
                    cx.notify();
                }
            })
            .ok();
        });
        self.connany._wait_task = Some(task);
    }

    fn open_connector_access(&mut self, connection_id: String, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.connany.error = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<serde_json::Value>(
                "connectors.access",
                with_device(json!({ "connection_id": connection_id }), &target),
            )
            .await;
            this.update(cx, |this, cx| match result {
                Ok(val) => {
                    if this.integration_device == target {
                        if let Some(url) = val["add_url"].as_str().filter(|u| !u.is_empty()) {
                            cx.open_url(url);
                        }
                    }
                }
                Err(err) => {
                    if this.integration_device == target {
                        this.connany.error = Some(format!("{err:#}"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn disconnect_connector(&mut self, connection_id: String, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.connany.confirm_disconnect = None;
        self.connany.expanded_connections.remove(&connection_id);
        self.connany.error = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<serde_json::Value>(
                "connectors.disconnect",
                with_device(json!({ "connection_id": connection_id }), &target),
            )
            .await;
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                match result {
                    Ok(_) => this.load_connany_overview(cx),
                    Err(err) => {
                        this.connany.error = Some(format!("{err:#}"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn render_integration_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        div()
            .flex()
            .items_end()
            .gap_5()
            .border_b_1()
            .border_color(theme.border)
            .children(IntegrationTab::ALL.into_iter().map(|tab| {
                let selected = self.connany.tab == tab;
                div()
                    .id(tab.label())
                    .pb_2()
                    .mb(px(-1.))
                    .border_b_2()
                    .border_color(if selected {
                        theme.primary
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .text_size(TEXT)
                    .font_weight(if selected {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if selected {
                        theme.foreground
                    } else {
                        theme.muted_foreground
                    })
                    .cursor_pointer()
                    .when(!selected, |this| this.hover(|this| this.text_color(theme.foreground)))
                    .child(t(tab.label()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.connany.tab = tab;
                        if tab == IntegrationTab::CloudAgents
                            && this.fastclaw.overview.is_none()
                            && !this.fastclaw.loading
                        {
                            this.load_fastclaw_overview(cx);
                        } else if tab == IntegrationTab::GrokBot
                            && this.grok_bot.overview.is_none()
                            && !this.grok_bot.loading
                        {
                            this.load_grok_bot_overview(cx);
                        } else if tab == IntegrationTab::ImChannels
                            && this.imc.overview.is_none()
                            && !this.imc.loading
                        {
                            this.load_imc_overview(cx);
                        }
                        cx.notify();
                    }))
            }))
    }

    pub(super) fn render_integrations(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.connany.tab {
            IntegrationTab::Connectors => {
                if self.connany.overview.is_none() && !self.connany.loading && self.connany.error.is_none() {
                    self.load_connany_overview(cx);
                }
            }
            IntegrationTab::CloudAgents => {
                if self.fastclaw.overview.is_none() && !self.fastclaw.loading && self.fastclaw.error.is_none() {
                    self.load_fastclaw_overview(cx);
                }
            }
            IntegrationTab::GrokBot => {
                if self.grok_bot.overview.is_none() && !self.grok_bot.loading && self.grok_bot.error.is_none() {
                    self.load_grok_bot_overview(cx);
                }
            }
            IntegrationTab::ImChannels => {
                if self.imc.overview.is_none() && !self.imc.loading && self.imc.error.is_none() {
                    self.load_imc_overview(cx);
                }
            }
        }

        let tab_body = match self.connany.tab {
            IntegrationTab::Connectors => self.render_connectors_tab(window, cx),
            IntegrationTab::CloudAgents => self.render_cloud_agents_tab(window, cx),
            IntegrationTab::GrokBot => self.render_grok_bot_tab(window, cx),
            IntegrationTab::ImChannels => self.render_im_channels_tab(window, cx),
        };

        div()
            .flex()
            .flex_col()
            .child(self.device_heading("Integrations", DeviceFilter::Integrations, cx))
            .child(self.render_integration_tabs(cx))
            .child(div().pt_4().child(tab_body))
            .into_any_element()
    }

    fn render_connectors_tab(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let overview = self.connany.overview.clone();
        let cfg = overview.as_ref().map(|o| o.config.clone()).unwrap_or_default();
        let connected = overview.as_ref().is_some_and(|o| o.connected);
        let is_remote = self.integration_device.is_some();

        let mut root = div().flex().flex_col();

        if let Some(error) = self.connany.error.clone() {
            root = root.child(Self::error_banner(error, cx));
        }

        if overview.is_none() && self.connany.loading {
            return root
                .child(Self::tab_toolbar(t("Loading…").into(), None, cx))
                .into_any_element();
        }

        if overview.is_none() && self.connany.error.is_some() {
            let retry = Button::new("connectors-retry-load")
                .outline()
                .small()
                .app_icon(IconName::RefreshCw)
                .app_label(t("Retry"))
                .on_click(cx.listener(|this, _, _, cx| this.load_connany_overview(cx)));
            return root
                .child(div().pt_3().flex().justify_start().child(retry))
                .into_any_element();
        }

        // Not signed in: guide user to Cloud account to sign in once.
        if cfg.mode == "none" || !cfg.configured {
            let sign_in_control: AnyElement = if is_remote {
                div().into_any_element()
            } else {
                Button::new("connectors-go-cloud-account")
                    .primary()
                    .app_label(t("Go to Cloud account"))
                    .on_click(cx.listener(|this, _, _, cx| this.show_cloud_account(cx)))
                    .into_any_element()
            };

            let card_row = div()
                .py_3p5()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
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
                                .child(t("Sign in to enable Connectors")),
                        )
                        .child(
                            div()
                                .text_size(TEXT)
                                .text_color(theme.muted_foreground)
                                .child(if is_remote {
                                    t("Sign in to Cloud account on that device to enable Connectors.")
                                } else {
                                    t("Sign in in Cloud account to connect third-party services and use them in chat.")
                                }),
                        ),
                )
                .child(sign_in_control);

            return root.child(Self::card(card_row, cx)).into_any_element();
        }

        // Signed in: show Connectors status & toggle card, followed by the catalog when connected.
        let (dot_color, status_label) = if !cfg.enabled {
            (theme.muted_foreground, t("Disabled"))
        } else if self.connany.loading {
            (theme.muted_foreground, t("Connecting…"))
        } else if connected {
            (theme.success, t("Connected"))
        } else {
            (theme.danger, t("Not connected"))
        };

        let subtitle = t("Connect third-party services for your agents to use in chat.");

        let header_controls = div()
            .flex()
            .items_center()
            .gap_2()
            .when(!connected && cfg.enabled && !self.connany.loading, |row| {
                row.child(
                    Button::new("retry-connectors")
                        .small()
                        .outline()
                        .app_icon(IconName::RefreshCw)
                        .app_label(t("Retry"))
                        .on_click(cx.listener(|this, _, _, cx| this.load_connany_overview(cx))),
                )
            })
            .child(
                Switch::new("connectors-enabled")
                    .checked(cfg.enabled)
                    .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                        this.toggle_connany_enabled(*enabled, cx);
                    })),
            );

        let header_row = div()
            .py_3p5()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(TEXT)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t("Connectors")),
                            )
                            .child(Self::status_dot(dot_color))
                            .child(
                                div()
                                    .text_size(TEXT)
                                    .text_color(theme.muted_foreground)
                                    .child(status_label),
                            ),
                    )
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(subtitle),
                    ),
            )
            .child(header_controls);

        root = root.child(Self::card(header_row, cx));

        if let Some(note) = self.connany.status_note.clone() {
            root = root.child(
                div()
                    .mt_3()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .bg(theme.secondary.opacity(0.6))
                    .text_size(TEXT)
                    .text_color(theme.foreground)
                    .child(note),
            );
        }

        if connected && cfg.enabled {
            if let Some(overview) = overview {
                root = root.child(self.render_connany_connectors(&overview, cx));
            }
        }

        root.into_any_element()
    }

    fn render_connany_connectors(&self, overview: &Overview, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let loading = self.connany.loading;
        let selected_cat = self.connany.selected_category.clone();
        let status_filter = self.connany.status_filter;

        // Index connections by connector slug.
        let mut by_connector: HashMap<&str, Vec<&ConnectionInfo>> = HashMap::new();
        for conn in &overview.connections {
            by_connector.entry(conn.connector.as_str()).or_default().push(conn);
        }

        // Count connectors matching selected category for each status option.
        let in_selected_cat: Vec<&ConnectorInfo> = overview
            .connectors
            .iter()
            .filter(|c| selected_cat.as_deref().is_none_or(|cat| c.category == cat))
            .collect();
        let total_in_cat = in_selected_cat.len();
        let connected_in_cat = in_selected_cat
            .iter()
            .filter(|c| {
                by_connector
                    .get(c.name.as_str())
                    .is_some_and(|list| list.iter().any(|conn| conn.status == "connected"))
            })
            .count();
        let disconnected_in_cat = total_in_cat.saturating_sub(connected_in_cat);

        let status_count = match status_filter {
            ConnectorStatusFilter::All => total_in_cat,
            ConnectorStatusFilter::Connected => connected_in_cat,
            ConnectorStatusFilter::Disconnected => disconnected_in_cat,
        };
        let status_label = format!("{} ({})", t(status_filter.label()), status_count);

        // Uniform 28px height across category pills, status dropdown, and refresh button so they align cleanly.
        let pill_height = px(28.);
        let pill = |id: SharedString, label: String, active: bool, target: Option<String>, cx: &mut Context<Self>| {
            let theme = cx.theme().clone();
            div()
                .id(id)
                .h(pill_height)
                .px_3()
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(rems(0.88))
                .cursor_pointer()
                .when(active, |el| {
                    el.bg(theme.foreground)
                        .text_color(theme.background)
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!active, |el| {
                    el.border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .text_color(theme.foreground)
                        .hover(|s| s.bg(theme.secondary))
                })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.connany.selected_category = target.clone();
                    cx.notify();
                }))
        };

        let mut pills = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .child(pill("cat-all".into(), t("All").into(), selected_cat.is_none(), None, cx));
        for cat in &overview.categories {
            let active = selected_cat.as_deref() == Some(cat.name.as_str());
            pills = pills.child(pill(
                SharedString::from(format!("cat-{}", cat.name)),
                cat.title.clone(),
                active,
                Some(cat.name.clone()),
                cx,
            ));
        }

        let settings = cx.entity().downgrade();
        let status_picker = Button::new("connector-status-filter")
            .small()
            .outline()
            .rounded_full()
            .h(pill_height)
            .app_label(status_label)
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                ConnectorStatusFilter::ALL.into_iter().fold(menu, |menu, choice| {
                    let count = match choice {
                        ConnectorStatusFilter::All => total_in_cat,
                        ConnectorStatusFilter::Connected => connected_in_cat,
                        ConnectorStatusFilter::Disconnected => disconnected_in_cat,
                    };
                    let settings = settings.clone();
                    let label = format!("{} ({count})", t(choice.label()));
                    menu.item(style::menu_item(label).checked(choice == status_filter).on_click(
                        move |_, _, cx| {
                            settings
                                .update(cx, |this, cx| {
                                    this.connany.status_filter = choice;
                                    cx.notify();
                                })
                                .ok();
                        },
                    ))
                })
            });

        let filter_bar = div()
            .mt_5()
            .flex()
            .items_start()
            .justify_between()
            .gap_4()
            .child(pills)
            .child(
                div()
                    .flex_none()
                    .h(pill_height)
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(status_picker)
                    .child(
                        Button::new("refresh-connectors")
                            .small()
                            .ghost()
                            .h(pill_height)
                            .app_icon(IconName::RefreshCw)
                            .disabled(loading)
                            .on_click(cx.listener(|this, _, _, cx| this.load_connany_overview(cx)))
                            .app_tooltip(t("Refresh")),
                    ),
            );

        let mut section = div().flex().flex_col().child(filter_bar);

        if overview.connectors.is_empty() {
            let empty = div()
                .py_3p5()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(if loading {
                    t("Loading connectors…")
                } else {
                    t("No connectors are available yet.")
                });
            return section.child(div().mt_3().child(Self::card(empty, cx))).into_any_element();
        }

        // Filter connectors by category + status, grouped by category.
        let matches_status = |c: &ConnectorInfo| -> bool {
            let is_conn = by_connector
                .get(c.name.as_str())
                .is_some_and(|list| list.iter().any(|conn| conn.status == "connected"));
            match status_filter {
                ConnectorStatusFilter::All => true,
                ConnectorStatusFilter::Connected => is_conn,
                ConnectorStatusFilter::Disconnected => !is_conn,
            }
        };

        let mut groups: Vec<(String, Vec<&ConnectorInfo>)> = Vec::new();
        let mut seen_cats: HashSet<&str> = HashSet::new();
        for cat in &overview.categories {
            seen_cats.insert(cat.name.as_str());
            if selected_cat.as_deref().is_some_and(|s| s != cat.name) {
                continue;
            }
            let items: Vec<&ConnectorInfo> = overview
                .connectors
                .iter()
                .filter(|c| c.category == cat.name && matches_status(c))
                .collect();
            if !items.is_empty() {
                groups.push((cat.title.clone(), items));
            }
        }
        if selected_cat.is_none() {
            let other: Vec<&ConnectorInfo> = overview
                .connectors
                .iter()
                .filter(|c| !seen_cats.contains(c.category.as_str()) && matches_status(c))
                .collect();
            if !other.is_empty() {
                groups.push((t("Other").into(), other));
            }
        }

        if groups.is_empty() {
            let empty = div()
                .py_3p5()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(t("No connectors match the current filter."));
            return section.child(div().mt_3().child(Self::card(empty, cx))).into_any_element();
        }

        let mut row_ix = 0usize;
        for (cat_title, items) in groups {
            let mut grid = div().grid().grid_cols(2).gap_3();
            for item in items {
                let conns = by_connector.get(item.name.as_str()).map(Vec::as_slice).unwrap_or(&[]);
                grid = grid.child(self.render_connector_card(row_ix, item, conns, cx));
                row_ix += 1;
            }
            section = section
                .child(
                    div()
                        .mt_5()
                        .mb_2()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(cat_title),
                )
                .child(grid);
        }

        section = section.child(
            div()
                .mt_4()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(t(
                    "Tip: You can also connect and use these services directly in any chat — just ask your agent (for example, \"Search my Notion pages\" or \"Check my Linear issues\").",
                )),
        );

        section.into_any_element()
    }

    fn render_connector_card(
        &self,
        ix: usize,
        item: &ConnectorInfo,
        conns: &[&ConnectionInfo],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let has_connected = conns.iter().any(|c| c.status == "connected");
        let has_reauth = !has_connected && conns.iter().any(|c| c.status == "reauth_required");
        let (status_color, status_text) = if has_connected {
            (theme.success, t("Connected"))
        } else if has_reauth {
            (theme.warning, t("Needs re-authorization"))
        } else {
            (theme.muted_foreground, t("Not connected"))
        };
        let is_connecting = self.connany.connecting.as_deref() == Some(item.name.as_str());
        let name = item.name.clone();
        let description = if item.description.is_empty() {
            tf("Let agents access your {name} data.", &[("name", item.title.clone())])
        } else {
            item.description.clone()
        };

        let action_btn = if has_connected {
            Button::new(("connect-connector", ix))
                .small()
                .outline()
                .app_label(if is_connecting { t("Connecting…") } else { t("Add account") })
                .disabled(self.connany.connecting.is_some())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.start_connector_auth(name.clone(), None, cx);
                }))
        } else {
            Button::new(("connect-connector", ix))
                .small()
                .primary()
                .app_label(if is_connecting { t("Connecting…") } else { t("Connect") })
                .disabled(self.connany.connecting.is_some())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.start_connector_auth(name.clone(), None, cx);
                }))
        };

        let mut card = div()
            .min_w_0()
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(render_connector_avatar(&item.name, &item.title, px(38.), px(21.), cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_x_2()
                                            .gap_y(px(2.))
                                            .child(
                                                div()
                                                    .text_size(TEXT)
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.foreground)
                                                    .child(item.title.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_size(rems(0.85))
                                                    .text_color(status_color)
                                                    .child(status_text),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(rems(0.9))
                                            .text_color(theme.muted_foreground)
                                            .line_height(relative(1.4))
                                            .child(description),
                                    ),
                            ),
                    )
                    .child(action_btn),
            );

        if !conns.is_empty() {
            let mut accounts = div().mt_auto().flex().flex_col().gap_1p5();
            for (acc_ix, conn) in conns.iter().enumerate() {
                accounts = accounts.child(self.render_inline_account_card(ix * 32 + acc_ix, acc_ix == 0, conn, cx));
            }
            card = card.child(accounts);
        }

        card.into_any_element()
    }

    fn render_inline_account_card(
        &self,
        key: usize,
        is_default: bool,
        conn: &ConnectionInfo,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let needs_reauth = conn.status == "reauth_required";
        let confirming = self.connany.confirm_disconnect.as_deref() == Some(conn.id.as_str());
        let expanded = self.connany.expanded_connections.contains(&conn.id) || confirming || needs_reauth || conn.needs_access;

        let cid_toggle = conn.id.clone();
        let cid_disc = conn.id.clone();
        let cid_ask = conn.id.clone();
        let cid_reauth = conn.id.clone();
        let cid_access = conn.id.clone();
        let connector_reauth = conn.connector.clone();

        let badge: AnyElement = if needs_reauth {
            div()
                .flex_none()
                .px_1p5()
                .py(px(1.))
                .rounded_md()
                .bg(theme.warning.opacity(0.14))
                .text_size(rems(0.78))
                .text_color(theme.warning)
                .child(t("Needs re-authorization"))
                .into_any_element()
        } else if is_default {
            div()
                .flex_none()
                .px_1p5()
                .py(px(1.))
                .rounded_md()
                .bg(theme.secondary)
                .border_1()
                .border_color(theme.border.opacity(0.6))
                .flex()
                .items_center()
                .gap(px(2.))
                .text_size(rems(0.78))
                .text_color(theme.foreground)
                .child(Icon::new(IconName::Check).size(px(11.)))
                .child(t("Default"))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .rounded_lg()
            .bg(theme.background)
            .border_1()
            .border_color(theme.border.opacity(0.6))
            .px_2p5()
            .py_2()
            .flex()
            .flex_col()
            .gap_1p5()
            .child(
                div()
                    .id(("conn-account-toggle", key))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .cursor_pointer()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .text_size(rems(0.88))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(conn.display_label()),
                            )
                            .child(badge),
                    )
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .size(px(13.))
                        .flex_none()
                        .text_color(theme.muted_foreground),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.connany.expanded_connections.remove(&cid_toggle) {
                            this.connany.expanded_connections.insert(cid_toggle.clone());
                        }
                        cx.notify();
                    })),
            )
            .when(conn.needs_access, |col| {
                col.child(
                    div()
                        .self_start()
                        .px_1p5()
                        .py(px(1.))
                        .rounded_md()
                        .bg(theme.warning.opacity(0.14))
                        .text_size(rems(0.78))
                        .text_color(theme.warning)
                        .child(t("Access required")),
                )
            })
            .when(expanded && !confirming, |col| {
                col.child(
                    div()
                        .pt_1p5()
                        .border_t_1()
                        .border_color(theme.border.opacity(0.5))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_end()
                        .gap_1p5()
                        .when(conn.needs_access, |btns| {
                            btns.child(
                                Button::new(("connector-access", key))
                                    .small()
                                    .outline()
                                    .app_icon(IconName::ExternalLink)
                                    .app_label(t("Grant access"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_connector_access(cid_access.clone(), cx);
                                    })),
                            )
                        })
                        .child(
                            Button::new(("connector-reconnect", key))
                                .small()
                                .outline()
                                .app_label(t("Reconnect"))
                                .disabled(self.connany.connecting.is_some())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.start_connector_auth(
                                        connector_reauth.clone(),
                                        Some(cid_reauth.clone()),
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new(("connector-disconnect", key))
                                .small()
                                .ghost()
                                .app_icon(IconName::Trash)
                                .app_label(t("Disconnect"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.connany.confirm_disconnect = Some(cid_ask.clone());
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(confirming, |col| {
                col.child(
                    div()
                        .pt_1p5()
                        .border_t_1()
                        .border_color(theme.border.opacity(0.5))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_size(rems(0.85))
                                .text_color(theme.muted_foreground)
                                .child(t("Disconnect this account?")),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    Button::new(("cancel-disconnect", key))
                                        .small()
                                        .ghost()
                                        .app_label(t("Cancel"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.connany.confirm_disconnect = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new(("confirm-disconnect", key))
                                        .small()
                                        .primary()
                                        .app_label(t("Disconnect"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.disconnect_connector(cid_disc.clone(), cx);
                                        })),
                                ),
                        ),
                )
            })
            .into_any_element()
    }

    // ---- Cloud Agent (FastClaw) ---------------------------------------------

    pub(super) fn load_fastclaw_overview(&mut self, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.fastclaw.loading = true;
        self.fastclaw.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result =
                device_call::<FastClawOverview>("fastclaw.overview", with_device(json!({}), &target)).await;
            let fallback_cfg = if result.is_err() {
                device_call::<FastClawPublicConfig>("fastclaw.config", with_device(json!({}), &target))
                    .await
                    .ok()
            } else {
                None
            };
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                this.fastclaw.loading = false;
                match result {
                    Ok(overview) => {
                        let base_url = overview.config.base_url.clone();
                        let agents = overview.agents.clone();
                        let connected = overview.connected;
                        this.fastclaw.overview = Some(overview);
                        this.fastclaw.error = None;
                        if connected {
                            this.sync_imported_fastclaw_bots(&base_url, &agents, cx);
                        }
                    }
                    Err(err) => {
                        if let Some(cfg) = fallback_cfg {
                            this.fastclaw.overview = Some(FastClawOverview {
                                config: cfg,
                                connected: false,
                                agents: Vec::new(),
                            });
                        }
                        this.fastclaw.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn ensure_fastclaw_inputs(&mut self, cfg: &FastClawPublicConfig, window: &mut Window, cx: &mut Context<Self>) {
        if self.fastclaw.base_url_input.is_some() && self.fastclaw.api_key_input.is_some() {
            return;
        }
        let base_url_val = if cfg.base_url.trim().is_empty() {
            FASTCLAW_DEFAULT_BASE_URL.to_string()
        } else {
            cfg.base_url.clone()
        };
        let api_placeholder = if cfg.has_api_key && !cfg.api_key_hint.is_empty() {
            tf("Leave blank to keep saved key ({hint})", &[("hint", cfg.api_key_hint.clone())])
        } else {
            "fc_…".to_string()
        };
        let base_url_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(FASTCLAW_DEFAULT_BASE_URL);
            input.set_value(base_url_val, window, cx);
            input
        });
        let api_key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(api_placeholder)
                .masked(true)
        });
        let mut had_url = !base_url_input.read(cx).value().trim().is_empty();
        let sub_url = cx.subscribe(&base_url_input, move |this, input, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                let cleared = this.fastclaw.error.take().is_some();
                let has_url = !input.read(cx).value().trim().is_empty();
                let changed = has_url != had_url;
                had_url = has_url;
                if cleared || changed {
                    cx.notify();
                }
            }
            InputEvent::PressEnter { .. } => this.save_fastclaw_config(cx),
            _ => {}
        });
        let mut had_key = !api_key_input.read(cx).value().trim().is_empty();
        let sub_key = cx.subscribe(&api_key_input, move |this, input, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                let cleared = this.fastclaw.error.take().is_some();
                let has_key = !input.read(cx).value().trim().is_empty();
                let changed = has_key != had_key;
                had_key = has_key;
                if cleared || changed {
                    cx.notify();
                }
            }
            InputEvent::PressEnter { .. } => this.save_fastclaw_config(cx),
            _ => {}
        });
        self.fastclaw.base_url_input = Some(base_url_input);
        self.fastclaw.api_key_input = Some(api_key_input);
        self.fastclaw._input_subs = vec![sub_url, sub_key];
    }

    fn clear_fastclaw_inputs(&mut self) {
        self.fastclaw.base_url_input = None;
        self.fastclaw.api_key_input = None;
        self.fastclaw._input_subs.clear();
    }

    fn save_fastclaw_config(&mut self, cx: &mut Context<Self>) {
        if self.fastclaw.saving {
            return;
        }
        let base_url = self
            .fastclaw
            .base_url_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_string())
            .unwrap_or_default();
        let api_key = self
            .fastclaw
            .api_key_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_string())
            .unwrap_or_default();
        let target = self.integration_device.clone();
        self.fastclaw.saving = true;
        self.fastclaw.error = None;
        self.fastclaw.status_note = None;
        self.fastclaw.confirm_remove = false;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = device_call::<FastClawOverview>(
                "fastclaw.save",
                with_device(
                    json!({
                        "base_url": base_url,
                        "api_key": api_key,
                        "enabled": true,
                    }),
                    &target,
                ),
            )
            .await;
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                this.fastclaw.saving = false;
                match result {
                    Ok(overview) => {
                        let count = overview.agents.len();
                        let saved_url = overview.config.base_url.clone();
                        let agents = overview.agents.clone();
                        this.fastclaw.overview = Some(overview);
                        this.fastclaw.editing_config = false;
                        this.fastclaw.error = None;
                        this.fastclaw.status_note = Some(tf(
                            "FastClaw connected ({n} agents).",
                            &[("n", count.to_string())],
                        ));
                        this.clear_fastclaw_inputs();
                        this.sync_imported_fastclaw_bots(&saved_url, &agents, cx);
                    }
                    Err(err) => {
                        this.fastclaw.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn toggle_fastclaw_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.fastclaw.error = None;
        self.fastclaw.status_note = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<FastClawPublicConfig>(
                "fastclaw.set_enabled",
                with_device(json!({ "enabled": enabled }), &target),
            )
            .await;
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                match result {
                    Ok(cfg) => {
                        if let Some(overview) = &mut this.fastclaw.overview {
                            overview.config = cfg;
                            if !enabled {
                                overview.connected = false;
                            }
                        }
                        if enabled {
                            this.load_fastclaw_overview(cx);
                        } else {
                            cx.notify();
                        }
                    }
                    Err(err) => {
                        this.fastclaw.error = Some(format!("{err:#}"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn remove_fastclaw_config(&mut self, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.fastclaw.confirm_remove = false;
        self.fastclaw.error = None;
        self.fastclaw.status_note = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<serde_json::Value>(
                "fastclaw.remove",
                with_device(json!({}), &target),
            )
            .await;
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                match result {
                    Ok(_) => {
                        this.fastclaw.overview = Some(FastClawOverview {
                            config: FastClawPublicConfig::default(),
                            connected: false,
                            agents: Vec::new(),
                        });
                        this.fastclaw.editing_config = false;
                        this.clear_fastclaw_inputs();
                        cx.notify();
                    }
                    Err(err) => {
                        this.fastclaw.error = Some(format!("{err:#}"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Refresh metadata of already-imported FastClaw bots when FastClaw's list refreshes.
    fn sync_imported_fastclaw_bots(&mut self, base_url: &str, agents: &[FastClawAgent], cx: &mut Context<Self>) {
        let Some(panel) = self.agent_panel.upgrade() else {
            return;
        };
        let target = self.integration_device.clone();
        let existing = panel.read(cx).imported_fastclaw_bots(target.as_deref());
        let to_refresh: Vec<FastClawAgent> = agents
            .iter()
            .filter(|remote| {
                existing.iter().any(|bot| {
                    bot.cloud_agent_id() == Some(remote.id.as_str())
                        && (bot.name != remote.title()
                            || bot.description != remote.description
                            || bot.model.as_deref().unwrap_or("") != remote.model.trim()
                            || bot.cloud.as_ref().map(|c| c.base_url.as_str()) != Some(base_url))
                })
            })
            .cloned()
            .collect();
        if !to_refresh.is_empty() {
            let url = base_url.to_string();
            panel.update(cx, |panel, cx| {
                let _ = panel.import_fastclaw_bots(url, to_refresh, target, cx);
            });
        }
    }

    fn import_fastclaw_agents_ui(&mut self, agents: Vec<FastClawAgent>, cx: &mut Context<Self>) {
        if agents.is_empty() {
            return;
        }
        let Some(panel) = self.agent_panel.upgrade() else {
            return;
        };
        let base_url = self
            .fastclaw
            .overview
            .as_ref()
            .map(|o| o.config.base_url.clone())
            .unwrap_or_default();
        let target = self.integration_device.clone();
        let single_name = (agents.len() == 1).then(|| agents[0].title());
        self.fastclaw.importing = true;
        self.fastclaw.error = None;
        let imported = panel.update(cx, |panel, cx| {
            panel.import_fastclaw_bots(base_url, agents, target, cx)
        });
        self.fastclaw.importing = false;
        match imported {
            Ok(bots) => {
                self.fastclaw.status_note = Some(match single_name {
                    Some(name) => tf("Imported {name}.", &[("name", name)]),
                    None => tf("Imported {n} cloud agents.", &[("n", bots.len().to_string())]),
                });
            }
            Err(err) => {
                self.fastclaw.error = Some(err);
            }
        }
        cx.notify();
    }

    fn open_fastclaw_agent_chat(
        &mut self,
        agent: FastClawAgent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.agent_panel.upgrade() else {
            return;
        };
        let target = self.integration_device.clone();
        let base_url = self
            .fastclaw
            .overview
            .as_ref()
            .map(|o| o.config.base_url.clone())
            .unwrap_or_default();

        // Ensure the agent is imported (or synced) as a read-only cloud bot first.
        let existing_id = panel
            .read(cx)
            .imported_fastclaw_bots(target.as_deref())
            .into_iter()
            .find(|b| b.cloud_agent_id() == Some(agent.id.as_str()))
            .map(|b| b.id);

        let bot_id = match existing_id {
            Some(id) => id,
            None => {
                let imported = panel.update(cx, |panel, cx| {
                    panel.import_fastclaw_bots(base_url, vec![agent], target, cx)
                });
                match imported {
                    Ok(mut list) => match list.pop() {
                        Some(bot) => bot.id,
                        None => return,
                    },
                    Err(err) => {
                        self.fastclaw.error = Some(err);
                        cx.notify();
                        return;
                    }
                }
            }
        };

        let opened = panel.update(cx, |panel, cx| {
            panel.open_cloud_bot(&bot_id, window, cx)
        });
        match opened {
            Ok(()) => window.close_dialog(cx),
            Err(err) => {
                self.fastclaw.error = Some(err);
                cx.notify();
            }
        }
    }

    fn render_fastclaw_brand_tile(&self, tile_size: Pixels, icon_size: Pixels, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let inner: AnyElement = if let Some(path) = self.product_icons.get("fastclaw") {
            img(path.clone())
                .size(icon_size)
                .rounded(px(4.))
                .object_fit(ObjectFit::Contain)
                .into_any_element()
        } else {
            Icon::new(IconName::Globe)
                .size(icon_size)
                .text_color(theme.foreground)
                .into_any_element()
        };
        div()
            .size(tile_size)
            .rounded(px(10.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(inner)
            .into_any_element()
    }

    fn render_cloud_agents_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let overview = self.fastclaw.overview.clone();
        let cfg = overview.as_ref().map(|o| o.config.clone()).unwrap_or_default();
        let connected = overview.as_ref().is_some_and(|o| o.connected);
        let show_form = !cfg.configured || self.fastclaw.editing_config;

        if show_form {
            self.ensure_fastclaw_inputs(&cfg, window, cx);
        }

        let mut root = div().flex().flex_col();

        if let Some(error) = self.fastclaw.error.clone() {
            root = root.child(Self::error_banner(crate::i18n::translate(&error), cx));
        }

        if overview.is_none() && self.fastclaw.loading {
            return root
                .child(Self::tab_toolbar(t("Loading…").into(), None, cx))
                .into_any_element();
        }

        if overview.is_none() && self.fastclaw.error.is_some() {
            let retry = Button::new("fastclaw-retry-load")
                .outline()
                .small()
                .app_icon(IconName::RefreshCw)
                .app_label(t("Retry"))
                .on_click(cx.listener(|this, _, _, cx| this.load_fastclaw_overview(cx)));
            return root
                .child(div().pt_3().flex().justify_start().child(retry))
                .into_any_element();
        }

        let (dot_color, status_label) = if !cfg.configured {
            (theme.muted_foreground, t("Not configured"))
        } else if !cfg.enabled {
            (theme.muted_foreground, t("Disabled"))
        } else if self.fastclaw.loading || self.fastclaw.saving {
            (theme.muted_foreground, t("Connecting…"))
        } else if connected {
            (theme.success, t("Connected"))
        } else {
            (theme.danger, t("Not connected"))
        };

        let subtitle = if cfg.configured {
            if !cfg.api_key_hint.is_empty() {
                format!("{}  ·  {}", cfg.base_url, cfg.api_key_hint)
            } else {
                cfg.base_url.clone()
            }
        } else {
            t("Connect your FastClaw server with Base URL and API Key to import cloud agents.").to_string()
        };

        let header_controls = div()
            .flex()
            .items_center()
            .gap_2()
            .when(cfg.configured && !show_form, |row| {
                row.when(!connected && cfg.enabled && !self.fastclaw.loading, |row| {
                    row.child(
                        Button::new("retry-fastclaw")
                            .small()
                            .outline()
                            .app_icon(IconName::RefreshCw)
                            .app_label(t("Retry"))
                            .on_click(cx.listener(|this, _, _, cx| this.load_fastclaw_overview(cx))),
                    )
                })
                .child(
                    Button::new("edit-fastclaw-config")
                        .small()
                        .outline()
                        .app_icon(IconName::Pencil)
                        .app_label(t("Configure"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.fastclaw.editing_config = true;
                            this.fastclaw.confirm_remove = false;
                            this.fastclaw.error = None;
                            this.clear_fastclaw_inputs();
                            cx.notify();
                        })),
                )
                .child(
                    Switch::new("fastclaw-enabled")
                        .checked(cfg.enabled)
                        .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                            this.toggle_fastclaw_enabled(*enabled, cx);
                        })),
                )
            });

        let header_row = div()
            .py_3p5()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(self.render_fastclaw_brand_tile(px(38.), px(22.), cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(TEXT)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child("FastClaw"),
                                    )
                                    .child(Self::status_dot(dot_color))
                                    .child(
                                        div()
                                            .text_size(TEXT)
                                            .text_color(theme.muted_foreground)
                                            .child(status_label),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(TEXT)
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(subtitle),
                            ),
                    ),
            )
            .child(header_controls);

        let mut card_body = div().flex().flex_col().child(header_row);

        if show_form {
            let base_url_input = self.fastclaw.base_url_input.clone();
            let api_key_input = self.fastclaw.api_key_input.clone();
            let saving = self.fastclaw.saving;
            let confirming_remove = self.fastclaw.confirm_remove;
            let has_url = base_url_input
                .as_ref()
                .is_some_and(|i| !i.read(cx).value().trim().is_empty());
            let has_key = cfg.has_api_key
                || api_key_input
                    .as_ref()
                    .is_some_and(|i| !i.read(cx).value().trim().is_empty());

            let form = div()
                .pt_3()
                .pb_4()
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .grid()
                        .grid_cols(2)
                        .gap_3()
                        .when_some(base_url_input, |row, input| {
                            row.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_size(rems(0.88))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(t("Base URL")),
                                    )
                                    .child(Input::new(&input).cleanable(true)),
                            )
                        })
                        .when_some(api_key_input, |row, input| {
                            row.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_size(rems(0.88))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(theme.foreground)
                                                    .child(t("API Key")),
                                            )
                                            .child(
                                                div()
                                                    .id("fastclaw-get-api-key")
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .text_size(rems(0.82))
                                                    .text_color(theme.primary)
                                                    .cursor_pointer()
                                                    .hover(|s| s.underline())
                                                    .child(t("Get API Key"))
                                                    .child(Icon::new(IconName::ExternalLink).size(px(12.)))
                                                    .on_click(cx.listener(|_, _, _, cx| {
                                                        cx.open_url(FASTCLAW_APIKEYS_URL);
                                                    })),
                                            ),
                                    )
                                    .child(Input::new(&input).mask_toggle()),
                            )
                        }),
                )
                .child(if confirming_remove {
                    div()
                        .pt_1()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_size(TEXT)
                                .text_color(theme.muted_foreground)
                                .child(t("Remove FastClaw configuration?")),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    Button::new("cancel-remove-fastclaw")
                                        .small()
                                        .ghost()
                                        .app_label(t("Cancel"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.fastclaw.confirm_remove = false;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("confirm-remove-fastclaw")
                                        .small()
                                        .primary()
                                        .app_label(t("Disconnect"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.remove_fastclaw_config(cx);
                                        })),
                                ),
                        )
                } else {
                    div()
                        .pt_1()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(div().when(cfg.configured, |left| {
                            left.child(
                                Button::new("remove-fastclaw")
                                    .small()
                                    .ghost()
                                    .app_icon(IconName::Trash)
                                    .app_label(t("Disconnect"))
                                    .disabled(saving)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.fastclaw.confirm_remove = true;
                                        cx.notify();
                                    })),
                            )
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .when(cfg.configured, |right| {
                                    right.child(
                                        Button::new("cancel-edit-fastclaw")
                                            .small()
                                            .ghost()
                                            .app_label(t("Cancel"))
                                            .disabled(saving)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.fastclaw.editing_config = false;
                                                this.fastclaw.confirm_remove = false;
                                                this.fastclaw.error = None;
                                                this.clear_fastclaw_inputs();
                                                cx.notify();
                                            })),
                                    )
                                })
                                .child(
                                    Button::new("save-fastclaw")
                                        .small()
                                        .primary()
                                        .app_label(if saving {
                                            t("Connecting…")
                                        } else {
                                            t("Save & Connect")
                                        })
                                        .disabled(saving || !has_url || !has_key)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.save_fastclaw_config(cx);
                                        })),
                                ),
                        )
                });

            card_body = card_body.child(form);
        }

        root = root.child(Self::card(card_body, cx));

        if let Some(note) = self.fastclaw.status_note.clone() {
            root = root.child(
                div()
                    .mt_3()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border.opacity(0.6))
                    .bg(theme.secondary.opacity(0.5))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::Check).size(px(14.)).flex_none().text_color(theme.success))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(TEXT)
                                    .text_color(theme.foreground)
                                    .child(note),
                            ),
                    )
                    .child(
                        div()
                            .id("dismiss-fastclaw-note")
                            .flex_none()
                            .p(px(2.))
                            .rounded_sm()
                            .text_color(theme.muted_foreground)
                            .cursor_pointer()
                            .hover(|s| s.text_color(theme.foreground).bg(theme.secondary))
                            .child(Icon::new(IconName::X).size(px(13.)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.fastclaw.status_note = None;
                                cx.notify();
                            })),
                    ),
            );
        }

        if connected && cfg.enabled {
            if let Some(overview) = overview {
                root = root.child(self.render_fastclaw_agents(&overview, cx));
            }
        }

        root.into_any_element()
    }

    fn render_fastclaw_agents(&self, overview: &FastClawOverview, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let loading = self.fastclaw.loading;
        let importing = self.fastclaw.importing;
        let filter = self.fastclaw.filter;
        let target = self.integration_device.as_deref();

        let imported_bots = self
            .agent_panel
            .upgrade()
            .map(|p| p.read(cx).imported_fastclaw_bots(target))
            .unwrap_or_default();
        let imported_by_remote_id: HashMap<&str, &crate::bots::Bot> = imported_bots
            .iter()
            .filter_map(|b| b.cloud_agent_id().map(|rid| (rid, b)))
            .collect();

        let total = overview.agents.len();
        let imported_count = overview
            .agents
            .iter()
            .filter(|a| imported_by_remote_id.contains_key(a.id.as_str()))
            .count();
        let not_imported_count = total.saturating_sub(imported_count);

        let pill_height = px(28.);
        let pill = |choice: CloudAgentFilter, count: usize, cx: &mut Context<Self>| {
            let theme = cx.theme().clone();
            let active = filter == choice;
            div()
                .id(SharedString::from(format!("fc-filter-{}", choice.label())))
                .h(pill_height)
                .px_3()
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(rems(0.88))
                .cursor_pointer()
                .when(active, |el| {
                    el.bg(theme.foreground)
                        .text_color(theme.background)
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!active, |el| {
                    el.border_1()
                        .border_color(theme.border)
                        .bg(theme.background)
                        .text_color(theme.foreground)
                        .hover(|s| s.bg(theme.secondary))
                })
                .child(format!("{} ({count})", t(choice.label())))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.fastclaw.filter = choice;
                    cx.notify();
                }))
        };

        let pills = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .children(CloudAgentFilter::ALL.into_iter().map(|choice| {
                let count = match choice {
                    CloudAgentFilter::All => total,
                    CloudAgentFilter::Imported => imported_count,
                    CloudAgentFilter::NotImported => not_imported_count,
                };
                pill(choice, count, cx)
            }));

        let all_agents = overview.agents.clone();
        let import_all_label = if importing {
            t("Importing…")
        } else if not_imported_count > 0 {
            t("Import all")
        } else {
            t("Sync all")
        };

        let toolbar = div()
            .mt_5()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(pills)
            .child(
                div()
                    .flex_none()
                    .h(pill_height)
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .when(!all_agents.is_empty(), |row| {
                        let btn = Button::new("import-all-fastclaw")
                            .small()
                            .h(pill_height)
                            .app_icon(IconName::Download)
                            .app_label(import_all_label)
                            .disabled(importing || loading)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.import_fastclaw_agents_ui(all_agents.clone(), cx);
                            }));
                        row.child(if not_imported_count > 0 { btn.primary() } else { btn.outline() })
                    })
                    .child(
                        Button::new("refresh-fastclaw")
                            .small()
                            .ghost()
                            .h(pill_height)
                            .app_icon(IconName::RefreshCw)
                            .disabled(loading)
                            .on_click(cx.listener(|this, _, _, cx| this.load_fastclaw_overview(cx)))
                            .app_tooltip(t("Refresh")),
                    ),
            );

        let mut section = div().flex().flex_col().child(toolbar);

        if overview.agents.is_empty() {
            let empty = div()
                .py_3p5()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(if loading {
                    t("Loading cloud agents…")
                } else {
                    t("No agents are accessible with this API key.")
                });
            return section
                .child(div().mt_3().child(Self::card(empty, cx)))
                .into_any_element();
        }

        let visible: Vec<&FastClawAgent> = overview
            .agents
            .iter()
            .filter(|a| {
                let is_imported = imported_by_remote_id.contains_key(a.id.as_str());
                match filter {
                    CloudAgentFilter::All => true,
                    CloudAgentFilter::Imported => is_imported,
                    CloudAgentFilter::NotImported => !is_imported,
                }
            })
            .collect();

        if visible.is_empty() {
            let empty = div()
                .py_3p5()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(t("No agents match the current filter."));
            return section
                .child(div().mt_3().child(Self::card(empty, cx)))
                .into_any_element();
        }

        let mut grid = div().grid().grid_cols(2).gap_3();
        for (ix, agent) in visible.into_iter().enumerate() {
            let imported = imported_by_remote_id.get(agent.id.as_str()).copied();
            grid = grid.child(self.render_fastclaw_agent_card(ix, agent, imported, cx));
        }

        section = section
            .child(
                div()
                    .mt_5()
                    .mb_2()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("FastClaw Agents")),
            )
            .child(grid)
            .child(
                div()
                    .mt_4()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t(
                        "Tip: Click any agent card to enter Bot mode and start chatting. Cloud agents run on FastClaw and cannot be edited locally.",
                    )),
            );

        section.into_any_element()
    }

    fn render_fastclaw_agent_card(
        &self,
        ix: usize,
        agent: &FastClawAgent,
        imported: Option<&crate::bots::Bot>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let is_imported = imported.is_some();
        let (status_color, status_text) = if is_imported {
            (theme.success, t("Imported"))
        } else {
            (theme.muted_foreground, t("Not imported"))
        };
        let avatar_code = imported.map(|b| b.avatar.clone()).unwrap_or_else(|| {
            let hash = agent
                .id
                .bytes()
                .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
            let (shape, color) = crate::bot_avatars::pick_default(hash);
            crate::bot_avatars::encode(shape.id, color.id)
        });
        let avatar_id = imported.map(|b| b.id.as_str()).unwrap_or(agent.id.as_str());
        let cleaned_desc = agent
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let model = agent.model.trim();
        let subtitle = if !cleaned_desc.is_empty() {
            cleaned_desc
        } else if !model.is_empty() {
            model.to_string()
        } else {
            t("FastClaw Cloud Agent").to_string()
        };

        let agent_for_card = agent.clone();
        let agent_for_btn = agent.clone();
        let action_btn = if is_imported {
            Button::new(("chat-fastclaw-agent", ix))
                .small()
                .outline()
                .app_icon(IconName::MessageCircle)
                .app_label(t("Chat"))
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_fastclaw_agent_chat(agent_for_btn.clone(), window, cx);
                }))
        } else {
            Button::new(("import-fastclaw-agent", ix))
                .small()
                .primary()
                .app_label(t("Import"))
                .disabled(self.fastclaw.importing)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.import_fastclaw_agents_ui(vec![agent_for_btn.clone()], cx);
                }))
        };

        div()
            .id(("fastclaw-agent-card", ix))
            .min_w_0()
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .hover(|s| s.border_color(theme.primary.opacity(0.55)).bg(theme.secondary.opacity(0.55)))
            .cursor_pointer()
            .p_4()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_fastclaw_agent_chat(agent_for_card.clone(), window, cx);
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().flex_none().child(crate::bots::avatar(&avatar_code, avatar_id, px(38.), cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(TEXT)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(agent.title()),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(rems(0.85))
                                            .text_color(status_color)
                                            .child(status_text),
                                    ),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(rems(0.88))
                                    .text_color(theme.muted_foreground)
                                    .child(subtitle),
                            ),
                    ),
            )
            .child(div().flex_none().child(action_btn))
            .into_any_element()
    }

    // ---- Grok Bot (Webhook relay via codeany.ai) ----------------------------

    pub(super) fn load_grok_bot_overview(&mut self, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.grok_bot.loading = true;
        self.grok_bot.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result =
                device_call::<GrokBotOverview>("grok_bot.overview", with_device(json!({}), &target)).await;
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                this.grok_bot.loading = false;
                match result {
                    Ok(overview) => {
                        this.grok_bot.overview = Some(overview);
                        this.grok_bot.error = None;
                    }
                    Err(err) => {
                        this.grok_bot.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn start_grok_bot_form(
        &mut self,
        existing: Option<&GrokBotEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.grok_bot.clear_inputs();
        self.grok_bot.error = None;
        self.grok_bot.confirm_delete = None;
        self.grok_bot.prompt_copied = false;

        let (id, name_val, desc_val, url_val, auth_mode, secret_hint) = match existing {
            Some(entry) => (
                entry.id.clone(),
                entry.name.clone(),
                entry.description.clone(),
                entry.webhook_url.clone(),
                entry.auth_mode,
                if entry.has_secret {
                    entry.secret_hint.clone()
                } else {
                    String::new()
                },
            ),
            None => (
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                GrokAuthMode::Bearer,
                String::new(),
            ),
        };

        self.grok_bot.editing_id = Some(id);
        self.grok_bot.auth_mode = auth_mode;
        self.grok_bot.editing_secret_hint = secret_hint.clone();

        let secret_placeholder = if !secret_hint.is_empty() {
            tf("Leave blank to keep saved key ({hint})", &[("hint", secret_hint)])
        } else if auth_mode == GrokAuthMode::StandardWebhooks {
            "whsec_…".to_string()
        } else {
            "crsr_…".to_string()
        };

        let name_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Grok Assistant");
            input.set_value(name_val, window, cx);
            input
        });
        let desc_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(t("Description (optional)"));
            input.set_value(desc_val, window, cx);
            input
        });
        let url_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("https://…");
            input.set_value(url_val, window, cx);
            input
        });
        let secret_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(secret_placeholder)
                .masked(true)
        });

        let mut had_name = !name_input.read(cx).value().trim().is_empty();
        let sub_name = cx.subscribe(&name_input, move |this, input, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                let cleared = this.grok_bot.error.take().is_some();
                let has_name = !input.read(cx).value().trim().is_empty();
                let changed = has_name != had_name;
                had_name = has_name;
                if cleared || changed {
                    cx.notify();
                }
            }
            InputEvent::PressEnter { .. } => this.save_grok_bot_form(cx),
            _ => {}
        });
        let sub_desc = cx.subscribe(&desc_input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                if this.grok_bot.error.take().is_some() {
                    cx.notify();
                }
            }
            InputEvent::PressEnter { .. } => this.save_grok_bot_form(cx),
            _ => {}
        });
        let mut had_url = !url_input.read(cx).value().trim().is_empty();
        let sub_url = cx.subscribe(&url_input, move |this, input, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                let cleared = this.grok_bot.error.take().is_some();
                let has_url = !input.read(cx).value().trim().is_empty();
                let changed = has_url != had_url;
                had_url = has_url;
                if cleared || changed {
                    cx.notify();
                }
            }
            InputEvent::PressEnter { .. } => this.save_grok_bot_form(cx),
            _ => {}
        });
        let mut had_secret = !secret_input.read(cx).value().trim().is_empty();
        let sub_secret = cx.subscribe(&secret_input, move |this, input, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                let cleared = this.grok_bot.error.take().is_some();
                let val = input.read(cx).value();
                let trimmed = val.trim();
                let has_secret = !trimmed.is_empty();
                let changed = has_secret != had_secret;
                had_secret = has_secret;
                let mut mode_changed = false;
                if trimmed.starts_with("whsec_")
                    && this.grok_bot.auth_mode != GrokAuthMode::StandardWebhooks
                {
                    this.grok_bot.auth_mode = GrokAuthMode::StandardWebhooks;
                    mode_changed = true;
                }
                if cleared || changed || mode_changed {
                    cx.notify();
                }
            }
            InputEvent::PressEnter { .. } => this.save_grok_bot_form(cx),
            _ => {}
        });

        self.grok_bot.name_input = Some(name_input);
        self.grok_bot.desc_input = Some(desc_input);
        self.grok_bot.url_input = Some(url_input);
        self.grok_bot.secret_input = Some(secret_input);
        self.grok_bot._input_subs = vec![sub_name, sub_desc, sub_url, sub_secret];
        cx.notify();
    }

    fn save_grok_bot_form(&mut self, cx: &mut Context<Self>) {
        if self.grok_bot.saving {
            return;
        }
        let id = self.grok_bot.editing_id.clone().unwrap_or_default();
        let name = self
            .grok_bot
            .name_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_string())
            .unwrap_or_default();
        let description = self
            .grok_bot
            .desc_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_string())
            .unwrap_or_default();
        let webhook_url = self
            .grok_bot
            .url_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_string())
            .unwrap_or_default();
        let secret = self
            .grok_bot
            .secret_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_string())
            .unwrap_or_default();
        let auth_mode = self.grok_bot.auth_mode;
        let target = self.integration_device.clone();

        self.grok_bot.saving = true;
        self.grok_bot.error = None;
        self.grok_bot.status_note = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = device_call::<serde_json::Value>(
                "grok_bot.save",
                with_device(
                    json!({
                        "id": id,
                        "name": name,
                        "description": description,
                        "webhook_url": webhook_url,
                        "auth_mode": auth_mode,
                        "secret": secret,
                    }),
                    &target,
                ),
            )
            .await;

            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                this.grok_bot.saving = false;
                match result {
                    Ok(val) => {
                        let saved_entry =
                            serde_json::from_value::<GrokBotEntry>(val["bot"].clone()).ok();
                        let overview =
                            serde_json::from_value::<GrokBotOverview>(val["overview"].clone()).ok();
                        if let Some(ov) = overview {
                            this.grok_bot.overview = Some(ov);
                        }
                        this.grok_bot.editing_id = None;
                        this.grok_bot.editing_secret_hint.clear();
                        this.grok_bot.clear_inputs();
                        this.grok_bot.error = None;
                        if let Some(entry) = saved_entry {
                            let saved_name = entry.name.clone();
                            let sync_res = this.agent_panel.upgrade().map(|panel| {
                                panel.update(cx, |panel, cx| {
                                    panel.sync_grok_bot(entry, target.clone(), cx)
                                })
                            });
                            if let Some(Err(err)) = sync_res {
                                this.grok_bot.error = Some(err);
                            } else {
                                this.grok_bot.status_note =
                                    Some(tf("Saved {name}.", &[("name", saved_name)]));
                            }
                        }
                    }
                    Err(err) => {
                        this.grok_bot.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn toggle_grok_bot_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.grok_bot.error = None;
        self.grok_bot.status_note = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<GrokBotPublicConfig>(
                "grok_bot.set_enabled",
                with_device(json!({ "enabled": enabled }), &target),
            )
            .await;
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                match result {
                    Ok(cfg) => {
                        if let Some(overview) = &mut this.grok_bot.overview {
                            overview.config = cfg;
                        }
                        cx.notify();
                    }
                    Err(err) => {
                        this.grok_bot.error = Some(format!("{err:#}"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn delete_grok_bot_entry(&mut self, entry_id: String, name: String, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.grok_bot.confirm_delete = None;
        self.grok_bot.error = None;
        self.grok_bot.status_note = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<GrokBotOverview>(
                "grok_bot.remove",
                with_device(json!({ "id": entry_id }), &target),
            )
            .await;
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                match result {
                    Ok(overview) => {
                        this.grok_bot.overview = Some(overview);
                        if this.grok_bot.editing_id.as_deref() == Some(entry_id.as_str()) {
                            this.grok_bot.editing_id = None;
                            this.grok_bot.clear_inputs();
                        }
                        if let Some(panel) = this.agent_panel.upgrade() {
                            panel.update(cx, |panel, cx| {
                                panel.delete_grok_bot(entry_id.clone(), target.clone(), cx);
                            });
                        }
                        this.grok_bot.status_note = Some(tf("Removed {name}.", &[("name", name)]));
                    }
                    Err(err) => {
                        this.grok_bot.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open_grok_bot_chat(
        &mut self,
        entry: GrokBotEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.agent_panel.upgrade() else {
            return;
        };
        let target = self.integration_device.clone();
        let existing_id = panel
            .read(cx)
            .imported_grok_bots(target.as_deref())
            .into_iter()
            .find(|b| b.cloud_agent_id() == Some(entry.id.as_str()))
            .map(|b| b.id);

        let bot_id = match existing_id {
            Some(id) => id,
            None => {
                let synced = panel.update(cx, |panel, cx| {
                    panel.sync_grok_bot(entry, target, cx)
                });
                match synced {
                    Ok(bot) => bot.id,
                    Err(err) => {
                        self.grok_bot.error = Some(err);
                        cx.notify();
                        return;
                    }
                }
            }
        };

        let opened = panel.update(cx, |panel, cx| {
            panel.open_cloud_bot(&bot_id, window, cx)
        });
        match opened {
            Ok(()) => window.close_dialog(cx),
            Err(err) => {
                self.grok_bot.error = Some(err);
                cx.notify();
            }
        }
    }

    fn copy_grok_setup_prompt(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(crate::grok_bot::setup_prompt()));
        let seq = self.grok_bot.prompt_copied_seq.wrapping_add(1);
        self.grok_bot.prompt_copied_seq = seq;
        self.grok_bot.prompt_copied = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(2000))
                .await;
            this.update(cx, |this, cx| {
                if this.grok_bot.prompt_copied_seq == seq {
                    this.grok_bot.prompt_copied = false;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn render_grok_brand_tile(&self, tile_size: Pixels, icon_size: Pixels, cx: &App) -> AnyElement {
        let theme = cx.theme();
        div()
            .size(tile_size)
            .rounded(px(10.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(crate::agent_icons::agent_icon(crate::grok_bot::PROVIDER, icon_size, cx))
            .into_any_element()
    }

    fn render_grok_bot_tab(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let overview = self.grok_bot.overview.clone();
        let cfg = overview.as_ref().map(|o| o.config.clone()).unwrap_or_default();
        let is_remote = self.integration_device.is_some();

        let mut root = div().flex().flex_col();

        if let Some(error) = self.grok_bot.error.clone() {
            root = root.child(Self::error_banner(crate::i18n::translate(&error), cx));
        }

        if overview.is_none() && self.grok_bot.loading {
            return root
                .child(Self::tab_toolbar(t("Loading…").into(), None, cx))
                .into_any_element();
        }

        if overview.is_none() && self.grok_bot.error.is_some() {
            let retry = Button::new("grok-retry-load")
                .outline()
                .small()
                .app_icon(IconName::RefreshCw)
                .app_label(t("Retry"))
                .on_click(cx.listener(|this, _, _, cx| this.load_grok_bot_overview(cx)));
            return root
                .child(div().pt_3().flex().justify_start().child(retry))
                .into_any_element();
        }

        // Not signed in: guide user to Cloud account to sign in once.
        if !cfg.signed_in {
            let sign_in_control: AnyElement = if is_remote {
                div().into_any_element()
            } else {
                Button::new("grok-go-cloud-account")
                    .primary()
                    .app_label(t("Go to Cloud account"))
                    .on_click(cx.listener(|this, _, _, cx| this.show_cloud_account(cx)))
                    .into_any_element()
            };

            let card_row = div()
                .py_3p5()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(self.render_grok_brand_tile(px(38.), px(24.), cx))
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
                                        .child(t("Sign in to enable Grok Bot")),
                                )
                                .child(
                                    div()
                                        .text_size(TEXT)
                                        .text_color(theme.muted_foreground)
                                        .child(if is_remote {
                                            t("Sign in to Cloud account on that device to enable Grok Bot.")
                                        } else {
                                            t("Sign in in Cloud account to relay replies from Grok Bot webhooks back into chat.")
                                        }),
                                ),
                        ),
                )
                .child(sign_in_control);

            return root.child(Self::card(card_row, cx)).into_any_element();
        }

        // Signed in: status + switch header card.
        let (dot_color, status_label) = if !cfg.enabled {
            (theme.muted_foreground, t("Disabled"))
        } else {
            (theme.success, t("Enabled"))
        };
        let subtitle = t("Chat with Grok Bot or Cursor Automations via webhook relay.");
        let is_editing = self.grok_bot.editing_id.is_some();

        let header_controls = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                Switch::new("grok-bot-enabled")
                    .checked(cfg.enabled)
                    .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                        this.toggle_grok_bot_enabled(*enabled, cx);
                    })),
            );

        let header_row = div()
            .py_3p5()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(self.render_grok_brand_tile(px(38.), px(24.), cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(TEXT)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(t("Grok Bot")),
                                    )
                                    .child(Self::status_dot(dot_color))
                                    .child(
                                        div()
                                            .text_size(TEXT)
                                            .text_color(theme.muted_foreground)
                                            .child(status_label),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(TEXT)
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(subtitle),
                            ),
                    ),
            )
            .child(header_controls);

        root = root.child(Self::card(header_row, cx));

        if let Some(note) = self.grok_bot.status_note.clone() {
            root = root.child(
                div()
                    .mt_3()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border.opacity(0.6))
                    .bg(theme.secondary.opacity(0.5))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::Check).size(px(14.)).flex_none().text_color(theme.success))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(TEXT)
                                    .text_color(theme.foreground)
                                    .child(note),
                            ),
                    )
                    .child(
                        div()
                            .id("dismiss-grok-note")
                            .flex_none()
                            .p(px(2.))
                            .rounded_sm()
                            .text_color(theme.muted_foreground)
                            .cursor_pointer()
                            .hover(|s| s.text_color(theme.foreground).bg(theme.secondary))
                            .child(Icon::new(IconName::X).size(px(13.)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.grok_bot.status_note = None;
                                cx.notify();
                            })),
                    ),
            );
        }

        if !cfg.enabled {
            return root.into_any_element();
        }

        if is_editing {
            root = root.child(div().mt_4().child(self.render_grok_bot_form(cx)));
        }

        let bots = overview.as_ref().map(|o| o.bots.as_slice()).unwrap_or(&[]);
        if bots.is_empty() {
            if !is_editing {
                let empty = div()
                    .py_4()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(t("No Grok Bots added yet.")),
                    )
                    .child(
                        Button::new("empty-add-grok-bot")
                            .small()
                            .primary()
                            .app_icon(IconName::Plus)
                            .app_label(t("Add Bot"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_grok_bot_form(None, window, cx);
                            })),
                    );
                root = root.child(div().mt_4().child(Self::card(empty, cx)));
            }
            return root.into_any_element();
        }

        let imported_bots = self
            .agent_panel
            .upgrade()
            .map(|p| p.read(cx).imported_grok_bots(self.integration_device.as_deref()))
            .unwrap_or_default();
        let imported_by_entry: HashMap<&str, &crate::bots::Bot> = imported_bots
            .iter()
            .filter_map(|b| b.cloud_agent_id().map(|id| (id, b)))
            .collect();

        let mut grid = div().grid().grid_cols(2).gap_3();
        for (ix, entry) in bots.iter().enumerate() {
            let synced = imported_by_entry.get(entry.id.as_str()).copied();
            grid = grid.child(self.render_grok_bot_card(ix, entry, synced, cx));
        }

        root = root
            .child(
                div()
                    .mt_5()
                    .mb_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(t("Grok Bot")),
                    )
                    .when(!is_editing, |row| {
                        row.child(
                            Button::new("add-grok-bot")
                                .small()
                                .primary()
                                .app_icon(IconName::Plus)
                                .app_label(t("Add Bot"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.start_grok_bot_form(None, window, cx);
                                })),
                        )
                    }),
            )
            .child(grid);

        root.into_any_element()
    }

    fn render_grok_bot_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let is_edit = self
            .grok_bot
            .editing_id
            .as_deref()
            .is_some_and(|id| !id.is_empty());
        let saving = self.grok_bot.saving;
        let auth_mode = self.grok_bot.auth_mode;
        let prompt_copied = self.grok_bot.prompt_copied;
        let setup_prompt = crate::grok_bot::setup_prompt();
        let has_name = self
            .grok_bot
            .name_input
            .as_ref()
            .is_some_and(|i| !i.read(cx).value().trim().is_empty());
        let has_url = self
            .grok_bot
            .url_input
            .as_ref()
            .is_some_and(|i| !i.read(cx).value().trim().is_empty());
        let has_secret = !self.grok_bot.editing_secret_hint.is_empty()
            || self
                .grok_bot
                .secret_input
                .as_ref()
                .is_some_and(|i| !i.read(cx).value().trim().is_empty());

        let settings = cx.entity().downgrade();
        let auth_selector = Button::new("grok-auth-mode")
            .w_full()
            .outline()
            .app_label(t(auth_mode.label()))
            .dropdown_caret(true)
            .disabled(saving)
            .dropdown_menu(move |menu, _, _| {
                GrokAuthMode::ALL.into_iter().fold(menu, |menu, mode| {
                    let settings = settings.clone();
                    menu.item(
                        style::menu_item(t(mode.label()))
                            .checked(mode == auth_mode)
                            .on_click(move |_, _, cx| {
                                settings
                                    .update(cx, |this, cx| {
                                        this.grok_bot.auth_mode = mode;
                                        cx.notify();
                                    })
                                    .ok();
                            }),
                    )
                })
            });

        let setup_guide = div()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .p_3()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(rems(0.88))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(t("Grok Bot Setup Prompt")),
                            )
                            .child(
                                div()
                                    .text_size(rems(0.82))
                                    .text_color(theme.muted_foreground)
                                    .child(t("Copy and send to your Grok Bot to create the webhook and enable automatic replies back to CodeAny.")),
                            ),
                    )
                    .child(
                        Button::new("copy-grok-setup-prompt")
                            .small()
                            .outline()
                            .app_icon(if prompt_copied { IconName::Check } else { IconName::Copy })
                            .app_label(if prompt_copied { t("Copied") } else { t("Copy prompt") })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.copy_grok_setup_prompt(cx);
                            })),
                    ),
            )
            .child(
                div()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border.opacity(0.7))
                    .bg(theme.background)
                    .px_3()
                    .py_2()
                    .text_size(rems(0.82))
                    .line_height(relative(1.5))
                    .text_color(theme.muted_foreground)
                    .child(gpui_kit::base::SelectableText::new(
                        "grok-setup-prompt-text",
                        setup_prompt,
                    )),
            );

        let form = div()
            .py_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_size(TEXT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(if is_edit { t("Edit Grok Bot") } else { t("Add Grok Bot") }),
            )
            .child(setup_guide)
            .child(
                div()
                    .grid()
                    .grid_cols(2)
                    .gap_3()
                    .when_some(self.grok_bot.name_input.clone(), |row, input| {
                        row.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_size(rems(0.88))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(t("Bot Name")),
                                )
                                .child(Input::new(&input).cleanable(true)),
                        )
                    })
                    .when_some(self.grok_bot.desc_input.clone(), |row, input| {
                        row.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_size(rems(0.88))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(t("Description (optional)")),
                                )
                                .child(Input::new(&input).cleanable(true)),
                        )
                    }),
            )
            .when_some(self.grok_bot.url_input.clone(), |col, input| {
                col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            div()
                                .text_size(rems(0.88))
                                .font_weight(FontWeight::MEDIUM)
                                .child(t("Webhook POST URL")),
                        )
                        .child(Input::new(&input).cleanable(true)),
                )
            })
            .child(
                div()
                    .grid()
                    .grid_cols(2)
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_size(rems(0.88))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(t("Auth Method")),
                            )
                            .child(auth_selector),
                    )
                    .when_some(self.grok_bot.secret_input.clone(), |row, input| {
                        row.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_size(rems(0.88))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(t("Secret / Key")),
                                )
                                .child(Input::new(&input).mask_toggle()),
                        )
                    }),
            )
            .child(
                div()
                    .pt_1()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-grok-bot-form")
                            .small()
                            .ghost()
                            .app_label(t("Cancel"))
                            .disabled(saving)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.grok_bot.editing_id = None;
                                this.grok_bot.editing_secret_hint.clear();
                                this.grok_bot.clear_inputs();
                                this.grok_bot.error = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("save-grok-bot-form")
                            .small()
                            .primary()
                            .app_label(t("Save"))
                            .disabled(saving || !has_name || !has_url || !has_secret)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_grok_bot_form(cx);
                            })),
                    ),
            );

        Self::card(form, cx).into_any_element()
    }

    fn render_grok_bot_card(
        &self,
        ix: usize,
        entry: &GrokBotEntry,
        synced: Option<&crate::bots::Bot>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let confirming = self.grok_bot.confirm_delete.as_deref() == Some(entry.id.as_str());
        let avatar_code = synced.map(|b| b.avatar.clone()).unwrap_or_else(|| {
            let hash = entry
                .id
                .bytes()
                .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
            let (shape, color) = crate::bot_avatars::pick_default(hash);
            crate::bot_avatars::encode(shape.id, color.id)
        });
        let avatar_id = synced.map(|b| b.id.as_str()).unwrap_or(entry.id.as_str());
        let cleaned_desc = entry
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let subtitle = if !cleaned_desc.is_empty() {
            cleaned_desc
        } else {
            url::Url::parse(&entry.webhook_url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| entry.webhook_url.clone())
        };

        let entry_for_card = entry.clone();
        let entry_for_chat = entry.clone();
        let entry_for_edit = entry.clone();
        let id_for_ask = entry.id.clone();
        let id_for_del = entry.id.clone();
        let name_for_del = entry.name.clone();

        div()
            .id(("grok-bot-card", ix))
            .min_w_0()
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .hover(|s| s.border_color(theme.primary.opacity(0.55)).bg(theme.secondary.opacity(0.55)))
            .cursor_pointer()
            .p_4()
            .flex()
            .flex_col()
            .gap_2p5()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_grok_bot_chat(entry_for_card.clone(), window, cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(div().flex_none().child(crate::bots::avatar(&avatar_code, avatar_id, px(38.), cx)))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_size(TEXT)
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.foreground)
                                                    .child(entry.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .px_1p5()
                                                    .py(px(1.))
                                                    .rounded_sm()
                                                    .bg(theme.background)
                                                    .border_1()
                                                    .border_color(theme.border.opacity(0.6))
                                                    .text_size(rems(0.74))
                                                    .text_color(theme.muted_foreground)
                                                    .child(entry.auth_mode.short_label()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(rems(0.88))
                                            .text_color(theme.muted_foreground)
                                            .child(subtitle),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new(("chat-grok-bot", ix))
                                    .small()
                                    .outline()
                                    .app_icon(IconName::MessageCircle)
                                    .app_label(t("Chat"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.open_grok_bot_chat(entry_for_chat.clone(), window, cx);
                                    })),
                            )
                            .child(
                                Button::new(("edit-grok-bot", ix))
                                    .small()
                                    .ghost()
                                    .app_icon(IconName::Pencil)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.start_grok_bot_form(Some(&entry_for_edit), window, cx);
                                    }))
                                    .app_tooltip(t("Edit")),
                            )
                            .child(
                                Button::new(("ask-delete-grok-bot", ix))
                                    .small()
                                    .ghost()
                                    .app_icon(IconName::Trash)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.grok_bot.confirm_delete = Some(id_for_ask.clone());
                                        cx.notify();
                                    }))
                                    .app_tooltip(t("Delete")),
                            ),
                    ),
            )
            .when(confirming, |card| {
                card.child(
                    div()
                        .pt_2()
                        .border_t_1()
                        .border_color(theme.border.opacity(0.6))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_size(rems(0.85))
                                .text_color(theme.muted_foreground)
                                .child(t("Delete this Grok Bot?")),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    Button::new(("cancel-del-grok-bot", ix))
                                        .small()
                                        .ghost()
                                        .app_label(t("Cancel"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.grok_bot.confirm_delete = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new(("confirm-del-grok-bot", ix))
                                        .small()
                                        .primary()
                                        .app_label(t("Delete"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.delete_grok_bot_entry(
                                                id_for_del.clone(),
                                                name_for_del.clone(),
                                                cx,
                                            );
                                        })),
                                ),
                        ),
                )
            })
            .into_any_element()
    }
}
