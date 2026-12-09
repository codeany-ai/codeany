//! Usage & Quotas panel — designed in CodeAny's native two-pane Settings
//! language: an agent navigation rail on the left (with live quota indicators)
//! and a unified telemetry deck on the right combining live radial quota dials,
//! a stacked activity histogram, cache efficiency, and model/time breakdowns.

use std::collections::{HashMap, HashSet};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    menu::DropdownMenu as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{
    agent_icons::agent_icon,
    agent_panel::AgentPanel,
    i18n::{t, tf},
    style::{
        self, AppButtonStyle as _,
        size::{ICON, TEXT},
    },
    usage::{
        AggregatedUsage, DeviceUsageSnapshot, LimitStatus, LimitWindow, ProviderLimits,
        UsageRange, aggregate_usage, canonical_agent_id, collect_local_snapshot_with_options,
        format_pct, format_reset_countdown, format_tokens_compact, format_usd,
        load_cached_snapshots, save_cached_snapshots, snapshot_from_threads,
    },
};

pub const WIDTH: f32 = 1040.;
pub const HEIGHT: f32 = 720.;
const FRAME_BORDER: Pixels = px(1.);
const NAV_WIDTH: f32 = 232.;
const CONTENT_PADDING: Pixels = px(28.);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MetricKind {
    #[default]
    Cost,
    Tokens,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum BreakdownKind {
    #[default]
    Model,
    Time,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum DeviceScope {
    #[default]
    Local,
    Remote(String),
}

pub struct UsagePanel {
    agent_panel: WeakEntity<AgentPanel>,
    /// `None` = Overview (all enabled agents); `Some(id)` = focused agent view.
    selected_agent: Option<String>,
    metric: MetricKind,
    range: UsageRange,
    breakdown: BreakdownKind,
    device_scope: DeviceScope,
    snapshots: Vec<DeviceUsageSnapshot>,
    last_refreshed_at: HashMap<String, i64>,
    loading: bool,
    generation: u64,
}

impl UsagePanel {
    pub fn new(agent_panel: &Entity<AgentPanel>, cx: &mut Context<Self>) -> Self {
        cx.observe(agent_panel, |_, _, cx| cx.notify()).detach();
        let cached = load_cached_snapshots();
        Self {
            agent_panel: agent_panel.downgrade(),
            selected_agent: None,
            metric: MetricKind::Cost,
            range: UsageRange::Past24h,
            breakdown: BreakdownKind::Model,
            device_scope: DeviceScope::Local,
            snapshots: cached,
            last_refreshed_at: HashMap::new(),
            loading: false,
            generation: 0,
        }
    }

    fn set_device_scope(&mut self, scope: DeviceScope, cx: &mut Context<Self>) {
        if self.device_scope == scope {
            return;
        }
        self.device_scope = scope;
        self.refresh(false, cx);
        cx.notify();
    }

    /// Refresh usage logs and live quota limits for the currently selected device.
    /// Pass `force = true` when the user clicks Refresh explicitly.
    pub fn refresh(&mut self, force: bool, cx: &mut Context<Self>) {
        let scope_key = self.device_filter_key().to_string();
        let has_snap = self
            .snapshots
            .iter()
            .any(|s| s.device_id.as_deref().unwrap_or("") == scope_key);
        // Skip redundant work if this device was refreshed within 30s.
        let now = chrono::Utc::now().timestamp();
        if !force
            && has_snap
            && self
                .last_refreshed_at
                .get(&scope_key)
                .is_some_and(|ts| now - ts < 30)
        {
            if self.loading {
                self.generation = self.generation.wrapping_add(1);
                self.loading = false;
                cx.notify();
            }
            return;
        }
        let Some(panel) = self.agent_panel.upgrade() else {
            return;
        };
        let target = {
            let p = panel.read(cx);
            let threads_ref = p.threads();
            match &self.device_scope {
                DeviceScope::Local => {
                    let enabled = p.enabled_agents_for(None);
                    let threads: Vec<_> = threads_ref
                        .iter()
                        .filter(|t| t.machine.is_none())
                        .cloned()
                        .collect();
                    Err((enabled, threads))
                }
                DeviceScope::Remote(id) => {
                    let name = p
                        .settings_devices()
                        .into_iter()
                        .find(|(d, _)| d == id)
                        .map(|(_, name)| name)
                        .unwrap_or_else(|| p.machine_name(id, None));
                    let enabled = p.enabled_agents_for(Some(id));
                    let threads: Vec<_> = threads_ref
                        .iter()
                        .filter(|t| t.machine.as_deref() == Some(id.as_str()))
                        .cloned()
                        .collect();
                    Ok((id.clone(), name, enabled, threads))
                }
            }
        };

        self.loading = true;
        self.generation = self.generation.wrapping_add(1);
        let seq = self.generation;
        cx.notify();

        let (tx, rx) = futures::channel::oneshot::channel();
        crate::agl_bridge::runtime().spawn(async move {
            let snap = match target {
                Err((local_enabled, local_threads)) => {
                    collect_local_snapshot_with_options(local_enabled, local_threads, force).await
                }
                Ok((id, name, enabled, threads)) => {
                    match crate::sync::fetch_remote_usage(&id, name.clone(), enabled, force).await {
                        Ok(snap) => snap,
                        Err(_) => snapshot_from_threads(Some(id), name, &threads),
                    }
                }
            };
            let _ = tx.send(snap);
        });

        cx.spawn(async move |this, cx| {
            let Ok(snap) = rx.await else { return };
            let _ = this.update(cx, |this, cx| {
                let key = snap.device_id.as_deref().unwrap_or("").to_string();
                if let Some(existing) = this
                    .snapshots
                    .iter_mut()
                    .find(|s| s.device_id.as_deref().unwrap_or("") == key)
                {
                    *existing = snap;
                } else {
                    this.snapshots.push(snap);
                }
                this.last_refreshed_at
                    .insert(key, chrono::Utc::now().timestamp());
                let to_save = this.snapshots.clone();
                crate::agl_bridge::runtime().spawn_blocking(move || {
                    save_cached_snapshots(&to_save);
                });
                if this.generation == seq {
                    this.loading = false;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn scoped_enabled_agents(&self, cx: &App) -> Vec<String> {
        let Some(panel) = self.agent_panel.upgrade() else {
            return Vec::new();
        };
        let p = panel.read(cx);
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let list = match &self.device_scope {
            DeviceScope::Local => p.enabled_agents_for(None),
            DeviceScope::Remote(id) => p.enabled_agents_for(Some(id)),
        };
        for a in list {
            let base = canonical_agent_id(&a);
            if seen.insert(base.clone()) {
                out.push(base);
            }
        }
        out
    }

    fn display_name(&self, agent: &str, cx: &App) -> String {
        let Some(panel) = self.agent_panel.upgrade() else {
            return agent.to_string();
        };
        let machine = match &self.device_scope {
            DeviceScope::Remote(id) => Some(id.as_str()),
            DeviceScope::Local => None,
        };
        panel.read(cx).agent_display_name_on(machine, agent)
    }

    fn device_filter_key(&self) -> &str {
        match &self.device_scope {
            DeviceScope::Local => "",
            DeviceScope::Remote(id) => id.as_str(),
        }
    }

    fn device_scope_label(&self, cx: &App) -> String {
        match &self.device_scope {
            DeviceScope::Local => crate::remote::this_name(),
            DeviceScope::Remote(id) => self
                .agent_panel
                .upgrade()
                .and_then(|p| {
                    let p = p.read(cx);
                    p.settings_devices()
                        .into_iter()
                        .find(|(d, _)| d == id)
                        .map(|(_, name)| name)
                        .or_else(|| Some(p.machine_name(id, None)))
                })
                .unwrap_or_else(|| id.clone()),
        }
    }

    /// Resolve limits per enabled agent for the current device scope.
    fn scoped_limits(&self, agents: &[String]) -> Vec<(String, Option<String>, ProviderLimits)> {
        let filter_key = self.device_filter_key();
        let relevant_snaps: Vec<&DeviceUsageSnapshot> = self
            .snapshots
            .iter()
            .filter(|s| s.device_id.as_deref().unwrap_or("") == filter_key)
            .collect();

        let mut out = Vec::new();
        for agent in agents {
            let matching: Vec<&ProviderLimits> = relevant_snaps
                .iter()
                .filter_map(|s| {
                    s.limits
                        .iter()
                        .find(|l| canonical_agent_id(&l.agent) == *agent)
                })
                .collect();

            if let Some(ok) = matching
                .iter()
                .copied()
                .find(|l| matches!(l.status, LimitStatus::Ok) && !l.windows.is_empty())
            {
                out.push((agent.clone(), None, ok.clone()));
            } else if let Some(first) = matching.first() {
                out.push((agent.clone(), None, (*first).clone()));
            } else {
                out.push((
                    agent.clone(),
                    None,
                    ProviderLimits {
                        agent: agent.clone(),
                        windows: Vec::new(),
                        status: if self.loading {
                            LimitStatus::Unavailable(t("Checking live limits…").into())
                        } else {
                            LimitStatus::Unsupported
                        },
                    },
                ));
            }
        }
        out
    }

    /// Lowest remaining quota % across an agent's active windows (for quick rail indicator).
    fn min_remaining_pct(&self, agent: &str) -> Option<f64> {
        let filter_key = self.device_filter_key();
        self.snapshots
            .iter()
            .filter(|s| s.device_id.as_deref().unwrap_or("") == filter_key)
            .flat_map(|s| s.limits.iter())
            .filter(|l| canonical_agent_id(&l.agent) == agent && matches!(l.status, LimitStatus::Ok))
            .flat_map(|l| l.windows.iter())
            .map(|w| w.remaining_pct)
            .reduce(f64::min)
    }

    /// CodeAny Settings-style surface card (`rounded_xl`, subtle border & tinted fill).
    fn card(content: impl IntoElement, cx: &App) -> Div {
        let theme = cx.theme();
        div()
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .child(content)
    }

    // ---- Left Navigation Rail (CodeAny Settings language) -------------------

    fn render_nav(
        &self,
        enabled: &[String],
        all_agg: &AggregatedUsage,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let inner_radius = (theme.radius_lg - FRAME_BORDER).max(px(0.));
        let entity = cx.entity().clone();
        let mut devices = self
            .agent_panel
            .upgrade()
            .map(|p| p.read(cx).settings_devices())
            .unwrap_or_default();
        let current_scope = self.device_scope.clone();
        if let DeviceScope::Remote(id) = &current_scope
            && !devices.iter().any(|(d, _)| d == id)
        {
            devices.push((id.clone(), self.device_scope_label(cx)));
        }
        let show_device_picker = !devices.is_empty();
        let scope_label = self.device_scope_label(cx);
        let local_name = crate::remote::this_name();

        let device_picker = show_device_picker.then(|| {
            Button::new("usage-device-picker")
                .outline()
                .w_full()
                .justify_between()
                .app_icon(IconName::Monitor)
                .app_label(scope_label)
                .dropdown_caret(true)
                .dropdown_menu(move |mut menu, _, _| {
                    let e = entity.clone();
                    menu = menu.item(
                        style::menu_item_with_badge(local_name.clone(), t("This device"))
                            .checked(current_scope == DeviceScope::Local)
                            .on_click(move |_, _, cx| {
                                e.update(cx, |this, cx| {
                                    this.set_device_scope(DeviceScope::Local, cx);
                                });
                            }),
                    );
                    for (id, name) in &devices {
                        let e = entity.clone();
                        let id_clone = id.clone();
                        let checked = current_scope == DeviceScope::Remote(id.clone());
                        menu = menu.item(
                            style::menu_item(name.clone())
                                .checked(checked)
                                .on_click(move |_, _, cx| {
                                    e.update(cx, |this, cx| {
                                        this.set_device_scope(
                                            DeviceScope::Remote(id_clone.clone()),
                                            cx,
                                        );
                                    });
                                }),
                        );
                    }
                    menu
                })
        });

        let overview_selected = self.selected_agent.is_none();
        let overview_item = div()
            .id("usage-nav-overview")
            .h(px(36.))
            .px_2()
            .flex()
            .items_center()
            .gap(px(10.))
            .rounded_lg()
            .text_size(TEXT)
            .cursor_pointer()
            .when(overview_selected, |el| el.bg(theme.list_active).font_weight(FontWeight::MEDIUM))
            .when(!overview_selected, |el| el.hover(|h| h.bg(theme.list_hover)))
            .child(
                Icon::new(IconName::LayoutGrid)
                    .size(ICON)
                    .text_color(if overview_selected {
                        theme.primary
                    } else {
                        theme.muted_foreground
                    }),
            )
            .child(t("Overview"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.selected_agent = None;
                cx.notify();
            }));

        let mut agent_items = Vec::with_capacity(enabled.len());
        for agent in enabled {
            let selected = self.selected_agent.as_deref() == Some(agent.as_str());
            let name = self.display_name(agent, cx);
            let min_rem = self.min_remaining_pct(agent);
            let summary = all_agg.providers.iter().find(|p| p.agent == *agent);
            let spend_or_tokens = match summary {
                Some(p) if p.cost.total() > 0.0 => format_usd(p.cost.total()),
                Some(p) if p.total_tokens() > 0 => format_tokens_compact(p.total_tokens()),
                _ => "—".into(),
            };
            let quota_badge = min_rem.map(|pct| {
                let color = quota_status_color(pct, &theme);
                div()
                    .px(px(6.))
                    .py(px(1.))
                    .rounded_full()
                    .bg(color.opacity(0.14))
                    .font_family(theme.mono_font_family.clone())
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(color)
                    .child(format!("{:.0}%", pct.round()))
            });

            let agent_id = agent.clone();
            agent_items.push(
                div()
                    .id(SharedString::from(format!("usage-nav-{agent}")))
                    .px_2()
                    .py(px(7.))
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .rounded_lg()
                    .cursor_pointer()
                    .when(selected, |el| el.bg(theme.list_active))
                    .when(!selected, |el| el.hover(|h| h.bg(theme.list_hover)))
                    .child(agent_icon(agent, px(18.), cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .when(selected, |el| el.font_weight(FontWeight::MEDIUM))
                                    .text_color(theme.foreground)
                                    .child(name),
                            )
                            .child(
                                div()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_size(px(11.))
                                    .text_color(theme.muted_foreground)
                                    .child(spend_or_tokens),
                            ),
                    )
                    .children(quota_badge)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_agent = Some(agent_id.clone());
                        cx.notify();
                    })),
            );
        }

        let sessions_label = if all_agg.total_sessions == 1 {
            t("1 session").to_string()
        } else {
            tf("{n} sessions", &[("n", all_agg.total_sessions.to_string())])
        };

        div()
            .w(px(NAV_WIDTH))
            .flex_none()
            .h_full()
            .px_4()
            .py_6()
            .flex()
            .flex_col()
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
                    .child(t("Usage")),
            )
            .when_some(device_picker, |el, picker| el.child(div().pb_4().child(picker)))
            .child(overview_item)
            .child(
                div()
                    .px_2()
                    .pt_5()
                    .pb_2()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(t("Enabled agents")),
            )
            .child(
                div()
                    .id("usage-nav-agents")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(agent_items),
            )
            .child(
                // Compact telemetry footer pinned at bottom of rail
                div()
                    .mt_3()
                    .pt_3()
                    .px_2()
                    .border_t_1()
                    .border_color(theme.border.opacity(0.75))
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.muted_foreground)
                            .child(tf(
                                "Total · {range}",
                                &[("range", t(self.range.label()).to_string())],
                            )),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(format_usd(all_agg.total_cost.total())),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.5))
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{} · {}",
                                format_tokens_compact(all_agg.total_tokens),
                                sessions_label
                            )),
                    ),
            )
    }

    // ---- Main Telemetry Deck ------------------------------------------------

    fn render_content(
        &self,
        enabled: &[String],
        agg: &AggregatedUsage,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let dark = theme.is_dark();
        let now = chrono::Utc::now().timestamp();

        let focused_agents: Vec<String> = match &self.selected_agent {
            Some(id) => vec![id.clone()],
            None => enabled.to_vec(),
        };
        let limits = self.scoped_limits(&focused_agents);

        let page_title = match &self.selected_agent {
            Some(id) => self.display_name(id, cx),
            None => t("Overview").into(),
        };

        let range_bar = div()
            .flex()
            .items_center()
            .gap(px(2.))
            .p(px(2.))
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.4))
            .children(UsageRange::ALL.into_iter().map(|range| {
                let active = self.range == range;
                div()
                    .id(SharedString::from(format!("usage-r-{}", range.label())))
                    .px(px(9.))
                    .py(px(3.))
                    .rounded(px(6.))
                    .text_size(px(12.))
                    .cursor_pointer()
                    .when(active, |el| {
                        el.bg(theme.background)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                    })
                    .when(!active, |el| {
                        el.text_color(theme.muted_foreground)
                            .hover(|h| h.text_color(theme.foreground))
                    })
                    .child(t(range.label()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.range = range;
                        cx.notify();
                    }))
            }));

        let top_header = div()
            .mb_5()
            .pr(px(34.))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .min_w_0()
                    .when_some(self.selected_agent.as_deref(), |el, agent| {
                        el.child(agent_icon(agent, px(22.), cx))
                    })
                    .child(
                        div()
                            .truncate()
                            .text_size(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(page_title),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .flex_none()
                    .child(range_bar)
                    .child(
                        Button::new("usage-refresh")
                            .ghost()
                            .small()
                            .text_color(if self.loading {
                                theme.foreground
                            } else {
                                theme.muted_foreground
                            })
                            .app_icon(if self.loading {
                                IconName::Loader
                            } else {
                                IconName::RefreshCw
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(true, cx)))
                            .app_tooltip(t("Refresh")),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(18.))
            .child(top_header)
            .child(self.render_quota_deck(&limits, now, dark, cx))
            .child(self.render_activity_card(agg, dark, cx))
            .child(self.render_breakdown_card(agg, dark, cx))
    }

    // ---- Section 1: Live Quotas (Radial Arc Gauge Tiles) --------------------

    fn render_quota_deck(
        &self,
        limits: &[(String, Option<String>, ProviderLimits)],
        now: i64,
        dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let single_agent = self.selected_agent.is_some();

        // Flatten active windows into radial dial tiles, keeping providers with
        // live windows first.
        let mut tiles: Vec<AnyElement> = Vec::new();
        let mut unsupported_agents: Vec<(String, String)> = Vec::new();

        for (agent, dev_tag, lim) in limits {
            let name = self.display_name(agent, cx);
            if !lim.windows.is_empty() {
                for w in &lim.windows {
                    tiles.push(
                        self.render_quota_dial_tile(
                            agent,
                            &name,
                            dev_tag.as_deref(),
                            w,
                            now,
                            dark,
                            !single_agent,
                            cx,
                        )
                        .into_any_element(),
                    );
                }
            } else {
                let reason = match &lim.status {
                    LimitStatus::Unavailable(msg) => msg.clone(),
                    LimitStatus::Unsupported => {
                        t("Live rate-limit quotas are not reported by this provider.").into()
                    }
                    LimitStatus::Ok => t("No active rate-limit window.").into(),
                };
                unsupported_agents.push((agent.clone(), reason));
            }
        }

        let section_header = div()
            .mb(px(8.))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(t("Live quotas")),
            )
            .when(self.loading, |el| {
                el.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme.muted_foreground)
                        .child(t("Updating…")),
                )
            });

        // Arrange dial tiles in crisp 2-column rows.
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut iter = tiles.into_iter();
        while let Some(first) = iter.next() {
            let second = iter.next();
            rows.push(
                div()
                    .flex()
                    .items_stretch()
                    .gap(px(10.))
                    .child(div().flex_1().min_w_0().child(first))
                    .child(match second {
                        Some(el) => div().flex_1().min_w_0().child(el),
                        None => div().flex_1().min_w_0(),
                    })
                    .into_any_element(),
            );
        }

        // For focused single-agent view with no live quota, show one clean status card;
        // on Overview, show compact muted chips for enabled agents without live quota APIs
        // only if there are any tiles, or a full calm card if none have live quotas.
        let unsupported_block = if unsupported_agents.is_empty() {
            None
        } else if single_agent || rows.is_empty() {
            let mut items = Vec::new();
            for (agent, reason) in unsupported_agents {
                let name = self.display_name(&agent, cx);
                items.push(
                    div()
                        .py(px(10.))
                        .px(px(14.))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(agent_icon(&agent, px(16.), cx))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(name),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(theme.muted_foreground)
                                .child(reason),
                        ),
                );
            }
            Some(Self::card(div().flex().flex_col().children(items), cx).into_any_element())
        } else {
            // Compact quiet footer note listing enabled agents that don't publish live quota windows.
            let names: Vec<String> = unsupported_agents
                .iter()
                .map(|(a, _)| self.display_name(a, cx))
                .collect();
            Some(
                div()
                    .mt(px(4.))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(11.5))
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(IconName::Info).size(px(12.)).flex_none())
                    .child(tf(
                        "No live quota API for {agents} — token & cost usage is tracked below.",
                        &[("agents", names.join(", "))],
                    ))
                    .into_any_element(),
            )
        };

        div()
            .flex()
            .flex_col()
            .child(section_header)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .children(rows)
                    .children(unsupported_block),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_quota_dial_tile(
        &self,
        agent: &str,
        agent_name: &str,
        device_tag: Option<&str>,
        w: &LimitWindow,
        now: i64,
        dark: bool,
        clickable: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let remaining = w.remaining_pct.clamp(0.0, 100.0);
        let expected = w.expected_remaining_pct(now);
        let arc_color = quota_status_color(remaining, &theme);
        let track_color = theme.foreground.opacity(if dark { 0.12 } else { 0.08 });
        let pace_color = theme.foreground.opacity(0.75);

        let reset_raw = format_reset_countdown(w.resets_at, now);
        let is_now = reset_raw == "resets now";
        let reset_label = if is_now {
            t("resets now").to_string()
        } else {
            reset_raw
        };

        let pace_badge: Option<(String, Hsla)> = match expected {
            Some(exp) => {
                let delta = remaining - exp;
                if remaining <= 12.0 {
                    Some((t("Low quota").into(), theme.danger))
                } else if delta < -10.0 {
                    Some((t("Fast burn").into(), theme.warning))
                } else {
                    Some((t("On pace").into(), theme.success))
                }
            }
            None if remaining >= 99.5 => Some((t("Quota available").into(), theme.success)),
            None => None,
        };

        let agent_id = agent.to_string();
        let tile_id = SharedString::from(format!("usage-dial-{agent}-{}", w.label));

        div()
            .id(tile_id)
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .px(px(14.))
            .py(px(12.))
            .flex()
            .items_center()
            .gap(px(14.))
            .when(clickable, |el| {
                el.cursor_pointer()
                    .hover(|h| h.bg(theme.list_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_agent = Some(agent_id.clone());
                        cx.notify();
                    }))
            })
            .child(
                // Signature radial arc gauge (48x48)
                div()
                    .relative()
                    .size(px(48.))
                    .flex_none()
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, (), window, _| {
                                paint_radial_gauge(
                                    bounds,
                                    (remaining / 100.0) as f32,
                                    expected.map(|e| (e / 100.0) as f32),
                                    arc_color,
                                    track_color,
                                    pace_color,
                                    window,
                                );
                            },
                        )
                        .size_full(),
                    )
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(format!("{:.0}%", remaining.round())),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .min_w_0()
                            .child(agent_icon(agent, px(14.), cx))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(format!("{agent_name} · {}", w.label)),
                            )
                            .when_some(device_tag, |el, dev| {
                                el.child(
                                    div()
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(theme.secondary)
                                        .text_size(px(10.5))
                                        .text_color(theme.muted_foreground)
                                        .child(dev.to_string()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .text_size(px(11.5))
                            .when_some(pace_badge, |el, (label, color)| {
                                el.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .text_color(color)
                                        .child(div().size(px(5.)).rounded_full().bg(color))
                                        .child(label),
                                )
                            })
                            .when(!reset_label.is_empty(), |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme.muted_foreground)
                                        .when(!is_now, |r| {
                                            r.child(Icon::new(IconName::RotateCw).size(px(10.5)))
                                        })
                                        .child(reset_label),
                                )
                            })
                            .when_some(w.extra.clone(), |el, extra| {
                                el.child(style::with_tooltip(
                                    div()
                                        .id(SharedString::from(format!("usage-credits-{agent}-{}", w.label)))
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme.muted_foreground)
                                        .child(tf("{n} credits", &[("n", extra)])),
                                    t("Extra credits available after hitting the included plan limit."),
                                ))
                            }),
                    ),
            )
    }

    // ---- Section 2: Activity Histogram + Cache & Token Efficiency -----------

    fn render_activity_card(
        &self,
        agg: &AggregatedUsage,
        dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let cost_mode = self.metric == MetricKind::Cost;
        let n = agg.buckets.len().max(1);

        // Build stacked columns: one Vec<(Hsla, f64)> per time bucket.
        let active_providers: Vec<(&str, Hsla)> = agg
            .providers
            .iter()
            .filter(|p| {
                if cost_mode {
                    p.cost.total() > 0.0
                } else {
                    p.total_tokens() > 0
                }
            })
            .map(|p| (p.agent.as_str(), agent_accent(&p.agent, dark)))
            .collect();

        let mut columns: Vec<Vec<(Hsla, f64)>> = vec![Vec::new(); n];
        let mut max_col = 0.0f64;
        for (idx, col) in columns.iter_mut().enumerate() {
            let mut sum = 0.0f64;
            for p in &agg.providers {
                let val = if cost_mode {
                    p.cost_series.get(idx).copied().unwrap_or(0.0)
                } else {
                    p.token_series.get(idx).copied().unwrap_or(0) as f64
                };
                if val > 0.0 {
                    col.push((agent_accent(&p.agent, dark), val));
                    sum += val;
                }
            }
            if sum > max_col {
                max_col = sum;
            }
        }

        let y_max = nice_axis_max(max_col, cost_mode);
        let fmt_y = |v: f64| -> String {
            if v <= 0.0 {
                "0".into()
            } else if cost_mode {
                format_usd(v)
            } else {
                format_tokens_compact(v.round() as u64)
            }
        };

        let x_left = agg.buckets.first().map(|b| b.short_label.clone()).unwrap_or_default();
        let x_mid = agg
            .buckets
            .get(agg.buckets.len() / 2)
            .map(|b| b.short_label.clone())
            .unwrap_or_default();
        let x_right = agg.buckets.last().map(|b| b.short_label.clone()).unwrap_or_default();

        let headline = if cost_mode {
            format_usd(agg.total_cost.total())
        } else {
            format_tokens_compact(agg.total_tokens)
        };
        let sessions_label = if agg.total_sessions == 1 {
            t("1 session").to_string()
        } else {
            tf("{n} sessions", &[("n", agg.total_sessions.to_string())])
        };

        let metric_toggle = div()
            .flex()
            .items_center()
            .gap(px(2.))
            .p(px(2.))
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background.opacity(0.6))
            .children([(MetricKind::Cost, "Cost"), (MetricKind::Tokens, "Tokens")].into_iter().map(
                |(kind, label)| {
                    let active = self.metric == kind;
                    div()
                        .id(SharedString::from(format!("usage-m-{label}")))
                        .px(px(9.))
                        .py(px(2.))
                        .rounded(px(5.))
                        .text_size(px(12.))
                        .cursor_pointer()
                        .when(active, |el| {
                            el.bg(theme.list_active)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                        })
                        .when(!active, |el| {
                            el.text_color(theme.muted_foreground)
                                .hover(|h| h.text_color(theme.foreground))
                        })
                        .child(t(label))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.metric = kind;
                            cx.notify();
                        }))
                },
            ));

        let legend_chips: Vec<AnyElement> = active_providers
            .iter()
            .map(|(agent, color)| {
                let name = self.display_name(agent, cx);
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .text_size(px(11.5))
                    .text_color(theme.muted_foreground)
                    .child(div().size(px(7.)).rounded(px(2.)).bg(*color))
                    .child(name)
                    .into_any_element()
            })
            .collect();

        // Cache hit rate + token mix
        let total_in = agg
            .uncached_input
            .saturating_add(agg.cached_input)
            .saturating_add(agg.cache_write);
        let hit_rate = if total_in > 0 {
            (agg.cached_input as f64 / total_in as f64) * 100.0
        } else {
            0.0
        };
        let uncached_all = agg.uncached_input.saturating_add(agg.cache_write);

        let c_cached = theme.primary;
        let c_uncached = theme.foreground.opacity(0.55);
        let c_output = theme.warning;
        let mix_sum = agg.total_tokens.max(1) as f32;
        let mix_segs: Vec<(f32, Hsla)> = [
            (agg.cached_input as f32 / mix_sum, c_cached),
            (uncached_all as f32 / mix_sum, c_uncached),
            (agg.output as f32 / mix_sum, c_output),
        ]
        .into_iter()
        .filter(|(f, _)| *f > 0.0)
        .collect();

        let grid_color = theme.border.opacity(if dark { 0.55 } else { 0.7 });
        let empty_bar_color = theme.foreground.opacity(if dark { 0.05 } else { 0.04 });
        let track_color = theme.border.opacity(0.6);

        let chart_title = if self.range.is_hourly() {
            t("Hourly activity")
        } else {
            t("Daily activity")
        };

        Self::card(
            div()
                .flex()
                .flex_col()
                .child(
                    // Card top header: title + headline metric + legend + Cost/Tokens toggle
                    div()
                        .px(px(18.))
                        .pt(px(16.))
                        .pb(px(12.))
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .flex()
                                        .items_baseline()
                                        .gap(px(10.))
                                        .child(
                                            div()
                                                .font_family(theme.mono_font_family.clone())
                                                .text_size(px(24.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(theme.foreground)
                                                .child(headline),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .text_color(theme.muted_foreground)
                                                .child(sessions_label),
                                        )
                                        .when(cost_mode, |el| {
                                            el.child(style::with_tooltip(
                                                div()
                                                    .id("usage-estimate-tip")
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(3.))
                                                    .text_size(px(11.5))
                                                    .text_color(theme.muted_foreground)
                                                    .child(t("API estimate"))
                                                    .child(Icon::new(IconName::Info).size(px(11.5))),
                                                t("Estimated from public API token rates. Actual billing may differ under subscriptions."),
                                            ))
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(12.))
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .text_color(theme.muted_foreground)
                                                .child(chart_title),
                                        )
                                        .children(legend_chips),
                                ),
                        )
                        .child(metric_toggle),
                )
                .child(
                    // Stacked vertical bar histogram
                    div()
                        .px(px(18.))
                        .pb(px(14.))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .items_stretch()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .w(px(46.))
                                        .h(px(148.))
                                        .flex_none()
                                        .flex()
                                        .flex_col()
                                        .justify_between()
                                        .items_end()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_size(px(10.5))
                                        .text_color(theme.muted_foreground)
                                        .child(fmt_y(y_max))
                                        .child(fmt_y(y_max / 2.0))
                                        .child("0"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .h(px(148.))
                                        .child(
                                            canvas(
                                                |_, _, _| (),
                                                move |bounds, (), window, _| {
                                                    paint_stacked_histogram(
                                                        bounds,
                                                        &columns,
                                                        y_max,
                                                        grid_color,
                                                        empty_bar_color,
                                                        window,
                                                    );
                                                },
                                            )
                                            .size_full(),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .ml(px(56.))
                                .mt(px(6.))
                                .flex()
                                .items_center()
                                .justify_between()
                                .font_family(theme.mono_font_family.clone())
                                .text_size(px(10.5))
                                .text_color(theme.muted_foreground)
                                .child(x_left)
                                .child(x_mid)
                                .child(x_right),
                        ),
                )
                .child(
                    // Integrated telemetry footer: Token Mix + Cache Efficiency & Savings
                    div()
                        .px(px(18.))
                        .py(px(14.))
                        .border_t_1()
                        .border_color(theme.border.opacity(0.7))
                        .flex()
                        .items_center()
                        .gap(px(20.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(7.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.foreground)
                                                .child(t("Token mix")),
                                        )
                                        .child(
                                            div()
                                                .font_family(theme.mono_font_family.clone())
                                                .text_size(px(11.5))
                                                .text_color(theme.muted_foreground)
                                                .child(tf(
                                                    "Cache hit {pct}",
                                                    &[("pct", format_pct(hit_rate))],
                                                )),
                                        ),
                                )
                                .child(
                                    div().h(px(6.)).w_full().child(
                                        canvas(
                                            |_, _, _| (),
                                            move |bounds, (), window, _| {
                                                paint_segmented_capsule(
                                                    bounds,
                                                    &mix_segs,
                                                    track_color,
                                                    window,
                                                );
                                            },
                                        )
                                        .size_full(),
                                    ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(px(12.))
                                        .text_size(px(11.5))
                                        .child(mix_legend_item(
                                            c_cached,
                                            t("Cached"),
                                            format_tokens_compact(agg.cached_input),
                                            &theme,
                                        ))
                                        .child(mix_legend_item(
                                            c_uncached,
                                            t("Uncached"),
                                            format_tokens_compact(uncached_all),
                                            &theme,
                                        ))
                                        .child(mix_legend_item(
                                            c_output,
                                            t("Output"),
                                            format_tokens_compact(agg.output),
                                            &theme,
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .w(px(1.))
                                .h(px(46.))
                                .bg(theme.border.opacity(0.75))
                                .flex_none(),
                        )
                        .child(
                            div()
                                .w(px(172.))
                                .flex_none()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme.muted_foreground)
                                        .child(t("Cache savings")),
                                )
                                .child(
                                    div()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_size(px(18.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.success)
                                        .child(format_usd(agg.total_cost.cache_savings)),
                                )
                                .child(
                                    div()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_size(px(11.))
                                        .text_color(theme.muted_foreground)
                                        .child(tf(
                                            "Total {tokens} tokens",
                                            &[("tokens", format_tokens_compact(agg.total_tokens))],
                                        )),
                                ),
                        ),
                ),
            cx,
        )
    }

    // ---- Section 3: Models / Timeline Breakdown Card ------------------------

    fn render_breakdown_card(
        &self,
        agg: &AggregatedUsage,
        dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().clone();
        let cost_mode = self.metric == MetricKind::Cost;
        let time_label = if agg.range.is_hourly() { "By hour" } else { "By day" };

        let toggle = div()
            .flex()
            .items_center()
            .gap(px(2.))
            .p(px(2.))
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background.opacity(0.6))
            .children(
                [
                    (BreakdownKind::Model, "By model"),
                    (BreakdownKind::Time, time_label),
                ]
                .into_iter()
                .map(|(kind, label)| {
                    let active = self.breakdown == kind;
                    div()
                        .id(SharedString::from(format!("usage-bd-{label}")))
                        .px(px(9.))
                        .py(px(2.))
                        .rounded(px(5.))
                        .text_size(px(12.))
                        .cursor_pointer()
                        .when(active, |el| {
                            el.bg(theme.list_active)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                        })
                        .when(!active, |el| {
                            el.text_color(theme.muted_foreground)
                                .hover(|h| h.text_color(theme.foreground))
                        })
                        .child(t(label))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.breakdown = kind;
                            cx.notify();
                        }))
                }),
            );

        struct Row {
            agent: Option<String>,
            label: String,
            cost: Option<f64>,
            share: f64,
            tokens: u64,
            accent: Hsla,
        }

        let rows: Vec<Row> = match self.breakdown {
            BreakdownKind::Model => {
                let mut models = agg.models.clone();
                if cost_mode {
                    models.sort_by(|a, b| {
                        b.cost
                            .unwrap_or(-1.0)
                            .partial_cmp(&a.cost.unwrap_or(-1.0))
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then_with(|| b.tokens.cmp(&a.tokens))
                    });
                } else {
                    models.sort_by(|a, b| b.tokens.cmp(&a.tokens));
                }
                models
                    .into_iter()
                    .map(|m| {
                        let share = if cost_mode {
                            if agg.total_cost.total() > 0.0 {
                                (m.cost.unwrap_or(0.0) / agg.total_cost.total()) * 100.0
                            } else {
                                0.0
                            }
                        } else if agg.total_tokens > 0 {
                            (m.tokens as f64 / agg.total_tokens as f64) * 100.0
                        } else {
                            0.0
                        };
                        let accent = agent_accent(&m.agent, dark);
                        Row {
                            agent: Some(m.agent),
                            label: m.model,
                            cost: m.cost,
                            share,
                            tokens: m.tokens,
                            accent,
                        }
                    })
                    .collect()
            }
            BreakdownKind::Time => agg
                .buckets
                .iter()
                .rev()
                .filter(|b| b.tokens > 0 || b.cost > 0.0)
                .map(|b| {
                    let share = if cost_mode {
                        if agg.total_cost.total() > 0.0 {
                            (b.cost / agg.total_cost.total()) * 100.0
                        } else {
                            0.0
                        }
                    } else if agg.total_tokens > 0 {
                        (b.tokens as f64 / agg.total_tokens as f64) * 100.0
                    } else {
                        0.0
                    };
                    Row {
                        agent: None,
                        label: b.label.clone(),
                        cost: Some(b.cost),
                        share,
                        tokens: b.tokens,
                        accent: theme.primary,
                    }
                })
                .collect(),
        };

        let body = if rows.is_empty() {
            div()
                .py(px(26.))
                .flex()
                .justify_center()
                .text_size(px(12.5))
                .text_color(theme.muted_foreground)
                .child(if self.loading {
                    t("Loading usage data…")
                } else {
                    t("No usage recorded in this period.")
                })
                .into_any_element()
        } else {
            let max_share = rows.iter().map(|r| r.share).fold(0.0f64, f64::max).max(1.0);
            let track = theme.foreground.opacity(if dark { 0.10 } else { 0.07 });
            let total_rows = rows.len();
            div()
                .flex()
                .flex_col()
                .children(rows.into_iter().enumerate().map(|(i, row)| {
                    let frac = (row.share / max_share).clamp(0.03, 1.0) as f32;
                    let accent = row.accent;
                    let is_last = i + 1 == total_rows;
                    let cost_el = match row.cost {
                        Some(c) => div()
                            .w(px(82.))
                            .text_right()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(format_usd(c))
                            .into_any_element(),
                        None => div()
                            .w(px(82.))
                            .text_right()
                            .text_size(px(12.))
                            .text_color(theme.muted_foreground)
                            .child(t("Unpriced"))
                            .into_any_element(),
                    };
                    div()
                        .px(px(18.))
                        .py(px(10.))
                        .when(!is_last, |el| {
                            el.border_b_1().border_color(theme.border.opacity(0.55))
                        })
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .when_some(row.agent.as_deref(), |el, a| {
                                    el.child(agent_icon(a, px(16.), cx))
                                })
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(row.label),
                                ),
                        )
                        .child(
                            // Compact right-side proportional meter pill + share %
                            div()
                                .w(px(124.))
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div().flex_1().h(px(5.)).child(
                                        canvas(
                                            |_, _, _| (),
                                            move |bounds, (), window, _| {
                                                window.paint_quad(
                                                    fill(bounds, track).corner_radii(px(2.5)),
                                                );
                                                let w = (bounds.size.width * frac).max(px(4.));
                                                let bar = Bounds {
                                                    origin: bounds.origin,
                                                    size: size(w, bounds.size.height),
                                                };
                                                window.paint_quad(
                                                    fill(bar, accent).corner_radii(px(2.5)),
                                                );
                                            },
                                        )
                                        .size_full(),
                                    ),
                                )
                                .child(
                                    div()
                                        .w(px(42.))
                                        .text_right()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_size(px(11.5))
                                        .text_color(theme.muted_foreground)
                                        .child(format_pct(row.share)),
                                ),
                        )
                        .child(
                            div()
                                .w(px(68.))
                                .text_right()
                                .font_family(theme.mono_font_family.clone())
                                .text_size(px(12.5))
                                .text_color(theme.foreground)
                                .child(format_tokens_compact(row.tokens)),
                        )
                        .child(cost_el)
                }))
                .into_any_element()
        };

        Self::card(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(18.))
                        .py(px(12.))
                        .border_b_1()
                        .border_color(theme.border.opacity(0.75))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(t("Breakdown")),
                        )
                        .child(toggle),
                )
                .child(body),
            cx,
        )
    }
}

impl Render for UsagePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let max_height = window.viewport_size().height - px(48.);
        let enabled = self.scoped_enabled_agents(cx);

        // If the selected agent was disabled or disappeared under a device filter, return to Overview.
        if let Some(sel) = &self.selected_agent
            && !enabled.iter().any(|a| a == sel)
        {
            self.selected_agent = None;
        }

        let now = chrono::Utc::now().timestamp();
        let filter_key = Some(self.device_filter_key());
        let all_agg = aggregate_usage(
            &self.snapshots,
            filter_key,
            &enabled,
            None,
            self.range,
            now,
        );
        let scoped_agg = match &self.selected_agent {
            None => all_agg.clone(),
            Some(agent) => aggregate_usage(
                &self.snapshots,
                filter_key,
                &enabled,
                Some(agent.as_str()),
                self.range,
                now,
            ),
        };

        div()
            .w_full()
            .min_w_0()
            .h(px(HEIGHT))
            .max_h(max_height)
            .flex()
            .text_color(theme.foreground)
            .rounded(theme.radius_lg)
            .border(FRAME_BORDER)
            .border_color(theme.border)
            .overflow_hidden()
            .bg(theme.background)
            .child(self.render_nav(&enabled, &all_agg, cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        div()
                            .id("usage-content")
                            .size_full()
                            .overflow_y_scroll()
                            .px(CONTENT_PADDING)
                            .py_6()
                            .child(self.render_content(&enabled, &scoped_agg, cx)),
                    )
                    .child(
                        // Matches Settings' floating top-right close button exactly
                        div().absolute().top(px(14.)).right(px(14.)).child(
                            Button::new("close-usage")
                                .ghost()
                                .small()
                                .app_icon(IconName::X)
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        ),
                    ),
            )
    }
}

fn mix_legend_item(color: Hsla, label: &'static str, value: String, theme: &gpui_kit::component::Theme) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(5.))
        .child(div().size(px(7.)).rounded(px(2.)).bg(color))
        .child(div().text_color(theme.muted_foreground).child(label))
        .child(
            div()
                .font_family(theme.mono_font_family.clone())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(value),
        )
}

// ---- Native GPUI Painters ---------------------------------------------------

/// Paint a crisp radial arc gauge (12 o'clock clockwise) with an optional
/// expected-pace indicator dot on the ring.
fn paint_radial_gauge(
    bounds: Bounds<Pixels>,
    remaining_frac: f32,
    expected_frac: Option<f32>,
    arc_color: Hsla,
    track_color: Hsla,
    pace_color: Hsla,
    window: &mut Window,
) {
    let cx = f32::from(bounds.origin.x) + f32::from(bounds.size.width) * 0.5;
    let cy = f32::from(bounds.origin.y) + f32::from(bounds.size.height) * 0.5;
    let stroke_w = 4.2f32;
    let r = (f32::from(bounds.size.width).min(f32::from(bounds.size.height)) * 0.5 - stroke_w).max(4.0);

    let full_circle = |steps: usize, start_angle: f32, sweep: f32, color: Hsla, window: &mut Window| {
        if sweep <= 0.001 {
            return;
        }
        let mut pb = PathBuilder::stroke(px(stroke_w));
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let a = start_angle + sweep * t;
            let pt = point(px(cx + r * a.cos()), px(cy + r * a.sin()));
            if i == 0 {
                pb.move_to(pt);
            } else {
                pb.line_to(pt);
            }
        }
        if let Ok(path) = pb.build() {
            window.paint_path(path, color);
        }
    };

    let start = -std::f32::consts::FRAC_PI_2;
    let tau = std::f32::consts::TAU;

    // 1. Background ring track
    full_circle(56, start, tau, track_color, window);

    // 2. Remaining quota arc + soft rounded endcaps
    let frac = remaining_frac.clamp(0.0, 1.0);
    if frac > 0.005 {
        let sweep = tau * frac;
        let steps = ((sweep / tau) * 56.0).ceil().max(8.0) as usize;
        full_circle(steps, start, sweep, arc_color, window);
        let cap_r = stroke_w * 0.5;
        for angle in [start, start + sweep] {
            let cap = Bounds {
                origin: point(px(cx + r * angle.cos() - cap_r), px(cy + r * angle.sin() - cap_r)),
                size: size(px(stroke_w), px(stroke_w)),
            };
            window.paint_quad(fill(cap, arc_color).corner_radii(px(cap_r)));
        }
    }

    // 3. Expected-pace radial marker dot
    if let Some(exp) = expected_frac {
        let a = start + tau * exp.clamp(0.0, 1.0);
        let dot_r = 2.4f32;
        let dot = Bounds {
            origin: point(px(cx + r * a.cos() - dot_r), px(cy + r * a.sin() - dot_r)),
            size: size(px(dot_r * 2.0), px(dot_r * 2.0)),
        };
        window.paint_quad(fill(dot, pace_color).corner_radii(px(dot_r)));
    }
}

/// Paint a crisp stacked vertical bar histogram (one column per hour or day).
fn paint_stacked_histogram(
    bounds: Bounds<Pixels>,
    columns: &[Vec<(Hsla, f64)>],
    y_max: f64,
    grid_color: Hsla,
    empty_bar_color: Hsla,
    window: &mut Window,
) {
    let left = f32::from(bounds.origin.x);
    let top = f32::from(bounds.origin.y) + 4.0;
    let width = f32::from(bounds.size.width).max(1.0);
    let height = (f32::from(bounds.size.height) - 6.0).max(1.0);
    let bottom = top + height;

    // 3 subtle horizontal reference lines (top, mid, baseline)
    for frac in [0.0f32, 0.5, 1.0] {
        let y = top + height * frac;
        let line = Bounds {
            origin: point(px(left), px(y)),
            size: size(px(width), px(1.)),
        };
        window.paint_quad(fill(line, grid_color));
    }

    let n = columns.len();
    if n == 0 || y_max <= 0.0 {
        return;
    }

    let slot_w = width / n as f32;
    let gap = if n > 40 {
        1.5
    } else if n > 16 {
        4.0
    } else {
        10.0
    };
    let bar_w = (slot_w - gap).clamp(2.5, 34.0);
    let seg_gap = 1.5f32;
    let radius = px((bar_w * 0.25).min(4.0));

    for (i, col) in columns.iter().enumerate() {
        let x = left + i as f32 * slot_w + (slot_w - bar_w) * 0.5;
        if col.is_empty() {
            // Subtle placeholder tick on empty buckets for rhythmic visual cadence
            let stub = Bounds {
                origin: point(px(x), px(bottom - 3.0)),
                size: size(px(bar_w), px(3.0)),
            };
            window.paint_quad(fill(stub, empty_bar_color).corner_radii(px(1.5)));
            continue;
        }

        let mut cursor_y = bottom;
        let count = col.len();
        for (s_idx, &(color, val)) in col.iter().enumerate() {
            let seg_h = ((val / y_max) as f32 * height).max(3.0);
            let y = (cursor_y - seg_h).max(top);
            let actual_h = (cursor_y - y).max(2.0);
            let is_top = s_idx + 1 == count;
            let is_bottom = s_idx == 0;
            let rect = Bounds {
                origin: point(px(x), px(y)),
                size: size(px(bar_w), px(actual_h)),
            };
            let radii = Corners {
                top_left: if is_top { radius } else { px(1.) },
                top_right: if is_top { radius } else { px(1.) },
                bottom_left: if is_bottom { px(1.5) } else { px(1.) },
                bottom_right: if is_bottom { px(1.5) } else { px(1.) },
            };
            window.paint_quad(fill(rect, color).corner_radii(radii));
            cursor_y = y - seg_gap;
            if cursor_y <= top {
                break;
            }
        }
    }
}

fn paint_segmented_capsule(
    bounds: Bounds<Pixels>,
    segs: &[(f32, Hsla)],
    track_color: Hsla,
    window: &mut Window,
) {
    let r = px(3.);
    if segs.is_empty() {
        window.paint_quad(fill(bounds, track_color).corner_radii(r));
        return;
    }
    let gap = px(2.);
    let total_gap = gap * (segs.len().saturating_sub(1) as f32);
    let usable_w = (bounds.size.width - total_gap).max(px(0.));
    let mut x = bounds.origin.x;
    for (idx, &(frac, color)) in segs.iter().enumerate() {
        let is_first = idx == 0;
        let is_last = idx + 1 == segs.len();
        let w = if is_last {
            (bounds.origin.x + bounds.size.width - x).max(px(3.))
        } else {
            (usable_w * frac).max(px(3.))
        };
        let rect = Bounds {
            origin: point(x, bounds.origin.y),
            size: size(w, bounds.size.height),
        };
        let radii = Corners {
            top_left: if is_first { r } else { px(0.) },
            bottom_left: if is_first { r } else { px(0.) },
            top_right: if is_last { r } else { px(0.) },
            bottom_right: if is_last { r } else { px(0.) },
        };
        window.paint_quad(fill(rect, color).corner_radii(radii));
        x += w + gap;
    }
}

fn nice_axis_max(raw: f64, cost_mode: bool) -> f64 {
    if !raw.is_finite() || raw <= 0.0 {
        return if cost_mode { 10.0 } else { 1_000.0 };
    }
    let exp = raw.log10().floor();
    let base = 10f64.powf(exp);
    let norm = raw / base;
    let nice = if norm <= 1.0 {
        1.0
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 3.0 {
        3.0
    } else if norm <= 5.0 {
        5.0
    } else if norm <= 6.0 {
        6.0
    } else if norm <= 8.0 {
        8.0
    } else {
        10.0
    };
    nice * base
}

fn quota_status_color(remaining_pct: f64, theme: &gpui_kit::component::Theme) -> Hsla {
    if remaining_pct <= 15.0 {
        theme.danger
    } else if remaining_pct <= 35.0 {
        theme.warning
    } else {
        theme.success
    }
}

fn agent_accent(agent: &str, dark: bool) -> Hsla {
    let base = canonical_agent_id(agent);
    match base.as_str() {
        "claude" => rgb(0xd97757).into(),
        "codex" => {
            if dark {
                rgb(0x7c8aff).into()
            } else {
                rgb(0x4f5ee6).into()
            }
        }
        "antigravity" => {
            if dark {
                rgb(0x38bdf8).into()
            } else {
                rgb(0x0284c7).into()
            }
        }
        "gemini" => rgb(0x3186ff).into(),
        "opencode" => rgb(0x10b981).into(),
        "cursor" => rgb(0x14b8a6).into(),
        "kimi" => rgb(0x2563eb).into(),
        "grok" => rgb(0x8b5cf6).into(),
        "pi" => rgb(0xd97706).into(),
        "openclaw" => rgb(0xef4444).into(),
        _ => {
            let palette = [0x6366f1, 0x14b8a6, 0xf59e0b, 0xec4899, 0x84cc16];
            let hash = base
                .bytes()
                .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
            rgb(palette[hash % palette.len()]).into()
        }
    }
}
