//! Settings → Integrations → IM Channels:
//! Global master switch, local `imc` sidecar status, and overview of all Bots
//! & Groups currently bound to WeChat / Telegram.
//! Individual WeChat / Telegram channels are connected directly from each Bot
//! or Group's menu (`··· → IM Channels…` or chat info popover → `IM Channels`).

use std::collections::HashMap;

use super::*;
use crate::imc::{
    Account as ImcAccount, Binding as ImcBinding, Overview as ImcOverview,
    PublicConfig as ImcPublicConfig, SaveBindingInput, StartLink,
};

#[derive(Default)]
pub(super) struct ImChannelsState {
    pub(super) overview: Option<ImcOverview>,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
    pub(super) status_note: Option<String>,
    pub(super) tg_links: HashMap<String, String>,
    pub(super) confirm_disconnect: Option<String>,
    pub(super) copied_link_account: Option<String>,
}

impl ImChannelsState {
    pub(super) fn reset_for_device(&mut self) {
        self.overview = None;
        self.loading = false;
        self.error = None;
        self.status_note = None;
        self.tg_links.clear();
        self.confirm_disconnect = None;
        self.copied_link_account = None;
    }
}

fn with_device(mut params: serde_json::Value, device: &Option<String>) -> serde_json::Value {
    if let Some(d) = device.as_deref().filter(|s| !s.is_empty()) {
        params["device"] = json!(d);
    }
    params
}

impl Settings {
    pub(super) fn load_imc_overview(&mut self, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.imc.loading = true;
        self.imc.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result =
                device_call::<ImcOverview>("imc.overview", with_device(json!({}), &target)).await;
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                this.imc.loading = false;
                match result {
                    Ok(overview) => {
                        this.imc.overview = Some(overview);
                        this.imc.error = None;
                    }
                    Err(err) => {
                        this.imc.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn toggle_imc_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let target = self.integration_device.clone();
        self.imc.error = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<ImcPublicConfig>(
                "imc.set_enabled",
                with_device(json!({ "enabled": enabled }), &target),
            )
            .await;
            this.update(cx, |this, cx| {
                if this.integration_device != target {
                    return;
                }
                match result {
                    Ok(cfg) => {
                        if let Some(overview) = &mut this.imc.overview {
                            overview.config = cfg;
                        }
                        if enabled {
                            this.load_imc_overview(cx);
                        } else {
                            cx.notify();
                        }
                    }
                    Err(err) => {
                        this.imc.error = Some(format!("{err:#}"));
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn save_imc_binding(&mut self, input: SaveBindingInput, cx: &mut Context<Self>) {
        let device = self.integration_device.clone();
        self.imc.error = None;
        cx.spawn(async move |this, cx| {
            let params = serde_json::to_value(&input).unwrap_or_else(|_| json!({}));
            let result =
                device_call::<ImcOverview>("imc.save_binding", with_device(params, &device)).await;
            this.update(cx, |this, cx| {
                if this.integration_device != device {
                    return;
                }
                match result {
                    Ok(overview) => {
                        this.imc.overview = Some(overview);
                        this.imc.error = None;
                    }
                    Err(err) => {
                        this.imc.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn create_or_open_telegram_link(&mut self, account_id: String, open_url: bool, cx: &mut Context<Self>) {
        if let Some(existing) = self.imc.tg_links.get(&account_id).cloned() {
            cx.write_to_clipboard(ClipboardItem::new_string(existing.clone()));
            self.imc.copied_link_account = Some(account_id);
            if open_url {
                cx.open_url(&existing);
            }
            cx.notify();
            return;
        }
        let device = self.integration_device.clone();
        self.imc.error = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<StartLink>(
                "imc.create_link",
                with_device(json!({ "account_id": account_id }), &device),
            )
            .await;
            this.update(cx, |this, cx| {
                if this.integration_device != device {
                    return;
                }
                match result {
                    Ok(link) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(link.url.clone()));
                        if open_url {
                            cx.open_url(&link.url);
                        }
                        this.imc.tg_links.insert(account_id.clone(), link.url);
                        this.imc.copied_link_account = Some(account_id);
                        this.imc.status_note = Some(t("Pairing link copied to clipboard.").into());
                    }
                    Err(err) => {
                        this.imc.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn disconnect_imc_account(&mut self, account_id: String, cx: &mut Context<Self>) {
        let device = self.integration_device.clone();
        self.imc.confirm_disconnect = None;
        self.imc.error = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<ImcOverview>(
                "imc.disconnect_account",
                with_device(json!({ "account_id": account_id }), &device),
            )
            .await;
            this.update(cx, |this, cx| {
                if this.integration_device != device {
                    return;
                }
                match result {
                    Ok(overview) => {
                        this.imc.tg_links.remove(&account_id);
                        this.imc.overview = Some(overview);
                        this.imc.status_note = Some(t("IM channel disconnected.").into());
                    }
                    Err(err) => {
                        this.imc.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn im_targets_for_current_device(&self, cx: &App) -> Vec<(String, String, String)> {
        self.agent_panel
            .upgrade()
            .map(|p| p.read(cx).im_targets_on_device(self.integration_device.as_deref()))
            .unwrap_or_default()
    }

    pub(super) fn render_im_channels_tab(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let overview = self.imc.overview.clone();
        let cfg = overview.as_ref().map(|o| o.config.clone()).unwrap_or_default();
        let targets = self.im_targets_for_current_device(cx);

        let mut root = div().flex().flex_col().gap_3();

        if let Some(error) = self.imc.error.clone() {
            root = root.child(Self::error_banner(error, cx));
        }
        if let Some(note) = self.imc.status_note.clone() {
            root = root.child(
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.45))
                    .text_size(TEXT)
                    .text_color(theme.foreground)
                    .child(note),
            );
        }

        if overview.is_none() && self.imc.loading {
            return root
                .child(Self::tab_toolbar(t("Loading…").into(), None, cx))
                .into_any_element();
        }

        let (dot_color, status_label) = if !cfg.binary_found {
            (theme.warning, t("Sidecar missing"))
        } else if !cfg.enabled {
            (theme.muted_foreground, t("Disabled"))
        } else if cfg.running {
            (theme.success, t("Running"))
        } else {
            (theme.muted_foreground, t("Standby"))
        };

        let subtitle = if !cfg.binary_found {
            "Place the `imc` binary in ~/.codeany/bin/imc (or set CODEANY_IMC_BIN) to enable local WeChat & Telegram channels.".to_string()
        } else if cfg.running && !cfg.version.is_empty() {
            format!(
                "Local imc sidecar ({}) — bind WeChat or Telegram inside any Bot or Group's menu (··· → IM Channels).",
                cfg.version
            )
        } else {
            "Each Bot or Group binds its own WeChat or Telegram channel via its menu (··· → IM Channels) or chat info popover.".to_string()
        };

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
                                    .child(t("IM Channels")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .text_size(rems(0.78))
                                    .text_color(theme.muted_foreground)
                                    .child(div().size(px(7.)).rounded_full().bg(dot_color))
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
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("imc-refresh")
                            .ghost()
                            .small()
                            .app_icon(IconName::RefreshCw)
                            .on_click(cx.listener(|this, _, _, cx| this.load_imc_overview(cx)))
                            .app_tooltip(t("Refresh")),
                    )
                    .child(
                        Switch::new("imc-enabled")
                            .checked(cfg.enabled)
                            .disabled(!cfg.binary_found)
                            .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                                this.toggle_imc_enabled(*enabled, cx);
                            })),
                    ),
            );

        root = root.child(Self::card(header_row, cx));

        let accounts = overview.as_ref().map(|o| o.accounts.clone()).unwrap_or_default();
        let bindings = overview.as_ref().map(|o| o.bindings.clone()).unwrap_or_default();

        let mut rows: Vec<(Option<ImcAccount>, Option<ImcBinding>)> = Vec::new();
        for acc in accounts {
            let b = bindings.iter().find(|b| b.account_id == acc.id).cloned();
            rows.push((Some(acc), b));
        }
        for b in bindings {
            if !rows
                .iter()
                .any(|(a, _)| a.as_ref().is_some_and(|acc| acc.id == b.account_id))
            {
                rows.push((None, Some(b)));
            }
        }

        if rows.is_empty() {
            root = root.child(
                div()
                    .py_3()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("No bots are connected to IM channels yet. Open any Bot or Group → IM Channels to bind WeChat or Telegram.")),
            );
        } else {
            for (ix, (acc, binding)) in rows.into_iter().enumerate() {
                root = root.child(self.render_imc_account_card(ix, acc, binding, &targets, cx));
            }
        }

        root.into_any_element()
    }

    fn render_imc_account_card(
        &self,
        ix: usize,
        acc: Option<ImcAccount>,
        binding: Option<ImcBinding>,
        targets: &[(String, String, String)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let account_id = acc
            .as_ref()
            .map(|a| a.id.clone())
            .or_else(|| binding.as_ref().map(|b| b.account_id.clone()))
            .unwrap_or_default();
        let channel = acc
            .as_ref()
            .map(|a| a.channel.clone())
            .or_else(|| binding.as_ref().map(|b| b.channel.clone()))
            .unwrap_or_default();
        let label = binding
            .as_ref()
            .map(|b| b.label.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| acc.as_ref().map(|a| a.external_id.clone()))
            .unwrap_or_else(|| account_id.clone());
        let status = acc.as_ref().map(|a| a.status.as_str()).unwrap_or("standby");

        let channel_name = match channel.as_str() {
            "wechat" => "WeChat".to_string(),
            "telegram" => "Telegram".to_string(),
            other => other.to_string(),
        };
        let status_color = match status {
            "active" => theme.success,
            "expired" => theme.warning,
            _ => theme.muted_foreground,
        };

        let cur_target_id = binding.as_ref().map(|b| b.target_id.clone()).unwrap_or_default();
        let cur_target_kind = binding
            .as_ref()
            .map(|b| b.target_kind.clone())
            .unwrap_or_else(|| "bot".into());
        let cur_owner_only = binding.as_ref().map(|b| b.owner_only).unwrap_or(true);
        let cur_enabled = binding.as_ref().map(|b| b.enabled).unwrap_or(true);
        let tg_paired = binding
            .as_ref()
            .is_some_and(|b| !b.allowed_senders.is_empty());

        let target_label = if cur_target_id.is_empty() {
            t("Unbound").to_string()
        } else {
            targets
                .iter()
                .find(|(k, id, _)| k == &cur_target_kind && id == &cur_target_id)
                .map(|(k, _, name)| {
                    if k == "group" {
                        format!("Group · {name}")
                    } else {
                        name.clone()
                    }
                })
                .unwrap_or_else(|| cur_target_id.clone())
        };

        let settings_weak = cx.entity().downgrade();
        let targets_menu = targets.to_vec();
        let acc_for_target = account_id.clone();
        let ch_for_target = channel.clone();
        let lbl_for_target = label.clone();
        let cur_kind_for_menu = cur_target_kind.clone();
        let cur_id_for_menu = cur_target_id.clone();

        let target_picker = Button::new(("imc-bind-target", ix))
            .outline()
            .small()
            .app_label(target_label)
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                targets_menu.iter().fold(menu, |menu, (kind, id, name)| {
                    let kind = kind.clone();
                    let id = id.clone();
                    let display = if kind == "group" {
                        format!("Group · {name}")
                    } else {
                        name.clone()
                    };
                    let checked = kind == cur_kind_for_menu && id == cur_id_for_menu;
                    let settings_weak = settings_weak.clone();
                    let input = SaveBindingInput {
                        account_id: acc_for_target.clone(),
                        channel: ch_for_target.clone(),
                        label: lbl_for_target.clone(),
                        target_id: id,
                        target_kind: kind,
                        owner_only: cur_owner_only,
                        enabled: cur_enabled,
                    };
                    menu.item(style::menu_item(display).checked(checked).on_click(
                        move |_, _, cx| {
                            let input = input.clone();
                            settings_weak
                                .update(cx, |this, cx| this.save_imc_binding(input, cx))
                                .ok();
                        },
                    ))
                })
            });

        let confirming = self.imc.confirm_disconnect.as_deref() == Some(account_id.as_str());
        let acc_for_ask = account_id.clone();
        let acc_for_del = account_id.clone();
        let acc_for_link = account_id.clone();
        let copied_link = self.imc.copied_link_account.as_deref() == Some(account_id.as_str());

        let row = div()
            .py_3()
            .flex()
            .flex_col()
            .gap_2p5()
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
                            .gap_2p5()
                            .child(crate::im_channel_dialog::channel_tile(&channel, px(30.), px(18.), cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_size(TEXT)
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .child(channel_name),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(4.))
                                                    .text_size(rems(0.75))
                                                    .text_color(theme.muted_foreground)
                                                    .child(div().size(px(6.)).rounded_full().bg(status_color))
                                                    .child(status.to_string()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(rems(0.80))
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child(label),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(target_picker)
                            .when(channel == "telegram" && tg_paired, |el| {
                                el.child(
                                    div()
                                        .px_2()
                                        .py(px(3.))
                                        .rounded_md()
                                        .bg(theme.success.opacity(0.12))
                                        .text_size(rems(0.76))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.success)
                                        .flex()
                                        .items_center()
                                        .gap(px(4.))
                                        .child(Icon::new(IconName::Check).size(px(12.)))
                                        .child(t("Paired")),
                                )
                            })
                            .when(channel == "telegram" && cur_owner_only && !tg_paired, |el| {
                                el.child(
                                    Button::new(("imc-tg-pair", ix))
                                        .primary()
                                        .small()
                                        .app_label(if copied_link {
                                            t("Link copied")
                                        } else {
                                            t("Pair on Telegram")
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.create_or_open_telegram_link(
                                                acc_for_link.clone(),
                                                true,
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .child(
                                Button::new(("imc-ask-disconnect", ix))
                                    .ghost()
                                    .small()
                                    .app_icon(IconName::Trash)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.imc.confirm_disconnect = Some(acc_for_ask.clone());
                                        cx.notify();
                                    }))
                                    .app_tooltip(t("Disconnect")),
                            ),
                    ),
            )
            .when(confirming, |el| {
                el.child(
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
                                .text_size(rems(0.84))
                                .text_color(theme.muted_foreground)
                                .child(t("Disconnect this IM channel and remove its local credentials?")),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    Button::new(("imc-cancel-disc", ix))
                                        .ghost()
                                        .small()
                                        .app_label(t("Cancel"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.imc.confirm_disconnect = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new(("imc-confirm-disc", ix))
                                        .primary()
                                        .small()
                                        .app_label(t("Disconnect"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.disconnect_imc_account(acc_for_del.clone(), cx);
                                        })),
                                ),
                        ),
                )
            });

        Self::card(row, cx).into_any_element()
    }
}
