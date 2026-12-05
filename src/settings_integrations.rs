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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum IntegrationTab {
    #[default]
    Connectors,
}

impl IntegrationTab {
    const ALL: [IntegrationTab; 1] = [IntegrationTab::Connectors];

    fn label(self) -> &'static str {
        match self {
            IntegrationTab::Connectors => "Connectors",
        }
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
        self.load_connany_overview(cx);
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
                cx.open_url(&url);
                if this.integration_device == target {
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
                    if let Some(url) = val["add_url"].as_str().filter(|u| !u.is_empty()) {
                        cx.open_url(url);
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
                        cx.notify();
                    }))
            }))
    }

    pub(super) fn render_integrations(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.connany.overview.is_none() && !self.connany.loading && self.connany.error.is_none() {
            self.load_connany_overview(cx);
        }

        let tab_body = match self.connany.tab {
            IntegrationTab::Connectors => self.render_connectors_tab(window, cx),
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

        // Not signed in: prompt to sign in with codeany.ai to enable Connectors.
        if cfg.mode == "none" || !cfg.configured {
            let pending_login =
                !is_remote && matches!(self.device_state.as_ref().map(|s| &s.login), Some(remote::Login::Pending));

            let sign_in_control: AnyElement = if is_remote {
                div().into_any_element()
            } else if pending_login {
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(t("Waiting for browser…")),
                    )
                    .child(
                        Button::new("cancel-connectors-login")
                            .ghost()
                            .app_label(t("Cancel"))
                            .on_click(cx.listener(|_this, _, _, cx| {
                                cx.spawn(async move |this, cx| {
                                    let _ = device_call::<serde_json::Value>("devices.cancel_login", json!({})).await;
                                    this.update(cx, |_, cx| cx.notify()).ok();
                                })
                                .detach();
                            })),
                    )
                    .into_any_element()
            } else {
                Button::new("connectors-sign-in")
                    .primary()
                    .app_label(t("Sign in with codeany.ai"))
                    .on_click(cx.listener(|this, _, _, cx| this.sign_in_browser(cx)))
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
                                    t("Sign in with codeany.ai on that device to enable Connectors.")
                                } else {
                                    t("Sign in with your codeany.ai account to connect third-party services and use them in chat.")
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

        let subtitle = match cfg.account.as_deref().filter(|s| !s.is_empty()) {
            Some(email) => format!("codeany.ai  ·  {email}"),
            None => t("Connect third-party services for your agents to use in chat.").to_string(),
        };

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
}
