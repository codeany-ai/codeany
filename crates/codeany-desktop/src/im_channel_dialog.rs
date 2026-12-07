//! Per-Bot / per-Group IM Channel binding dialog:
//! - Opened directly from a Bot or Group's menu / chat info popover.
//! - Each Bot (or Group) supports one account per IM channel (WeChat, Telegram),
//!   rendered as a clean per-channel card with brand logo and inline setup.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
    menu::DropdownMenu as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::json;

use crate::desktop_devices::call as device_call;
use crate::i18n::{t, tf};
use crate::imc::{
    Account as ImcAccount, Binding as ImcBinding, Overview as ImcOverview, SaveBindingInput,
    StartLink, WeChatLoginStart, WeChatLoginStatus,
};
use crate::style::AppButtonStyle as _;
use crate::style::layout;
use crate::style::size::TEXT;

pub const WIDTH: f32 = 500.;

fn channel_logo(channel: &str) -> Option<Arc<Image>> {
    static WECHAT: OnceLock<Arc<Image>> = OnceLock::new();
    static TELEGRAM: OnceLock<Arc<Image>> = OnceLock::new();
    match channel {
        "wechat" => Some(
            WECHAT
                .get_or_init(|| {
                    Arc::new(Image::from_bytes(
                        ImageFormat::Png,
                        include_bytes!("../../../assets/channels/wechat.png").to_vec(),
                    ))
                })
                .clone(),
        ),
        "telegram" => Some(
            TELEGRAM
                .get_or_init(|| {
                    Arc::new(Image::from_bytes(
                        ImageFormat::Svg,
                        include_bytes!("../../../assets/channels/telegram.svg").to_vec(),
                    ))
                })
                .clone(),
        ),
        _ => None,
    }
}

/// Render a channel's brand logo inside a crisp rounded tile.
pub(crate) fn channel_tile(
    channel: &str,
    tile_size: Pixels,
    icon_size: Pixels,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let inner: AnyElement = if let Some(image) = channel_logo(channel) {
        img(image)
            .size(icon_size)
            .object_fit(ObjectFit::Contain)
            .into_any_element()
    } else {
        Icon::new(IconName::Send)
            .size(icon_size)
            .text_color(theme.muted_foreground)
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

struct WeChatQrSession {
    session_id: String,
    qr_image: Option<Arc<Image>>,
    status: String,
}

pub struct ImChannelDialog {
    target_kind: String, // "bot" | "group"
    target_id: String,
    target_name: String,
    device: Option<String>,
    overview: Option<ImcOverview>,
    loading: bool,
    error: Option<String>,
    status_note: Option<String>,
    wechat_qr: Option<WeChatQrSession>,
    wechat_starting: bool,
    _wechat_poll_task: Option<Task<()>>,
    adding_telegram: bool,
    tg_token_input: Option<Entity<InputState>>,
    tg_connecting: bool,
    _tg_subs: Vec<Subscription>,
    tg_links: HashMap<String, String>,
    copied_link_account: Option<String>,
    confirm_disconnect: Option<String>,
}

fn with_device(mut params: serde_json::Value, device: &Option<String>) -> serde_json::Value {
    if let Some(d) = device.as_deref().filter(|s| !s.is_empty()) {
        params["device"] = json!(d);
    }
    params
}

impl ImChannelDialog {
    pub fn new(
        target_kind: String,
        target_id: String,
        target_name: String,
        device: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut dialog = Self {
            target_kind,
            target_id,
            target_name,
            device,
            overview: None,
            loading: false,
            error: None,
            status_note: None,
            wechat_qr: None,
            wechat_starting: false,
            _wechat_poll_task: None,
            adding_telegram: false,
            tg_token_input: None,
            tg_connecting: false,
            _tg_subs: Vec::new(),
            tg_links: HashMap::new(),
            copied_link_account: None,
            confirm_disconnect: None,
        };
        dialog.load_overview(cx);
        dialog
    }

    fn load_overview(&mut self, cx: &mut Context<Self>) {
        let device = self.device.clone();
        self.loading = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result =
                device_call::<ImcOverview>("imc.overview", with_device(json!({}), &device)).await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok(overview) => {
                        this.overview = Some(overview);
                        this.error = None;
                    }
                    Err(err) => {
                        this.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn start_wechat_login(&mut self, cx: &mut Context<Self>) {
        let device = self.device.clone();
        self.wechat_starting = true;
        self.adding_telegram = false;
        self.confirm_disconnect = None;
        self.error = None;
        self.status_note = None;
        self._wechat_poll_task = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = device_call::<WeChatLoginStart>(
                "imc.wechat_login_start",
                with_device(json!({}), &device),
            )
            .await;
            this.update(cx, |this, cx| {
                this.wechat_starting = false;
                match result {
                    Ok(started) => {
                        let qr_img = crate::settings::qr_image(&started.qr_code_img);
                        let session_id = started.session_id.clone();
                        this.wechat_qr = Some(WeChatQrSession {
                            session_id: session_id.clone(),
                            qr_image: qr_img,
                            status: "wait".into(),
                        });
                        this.poll_wechat_login(session_id, cx);
                    }
                    Err(err) => {
                        this.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn poll_wechat_login(&mut self, session_id: String, cx: &mut Context<Self>) {
        let device = self.device.clone();
        let target_kind = self.target_kind.clone();
        let target_id = self.target_id.clone();
        let task = cx.spawn(async move |this, cx| {
            loop {
                let res = device_call::<WeChatLoginStatus>(
                    "imc.wechat_login_poll",
                    with_device(
                        json!({
                            "sessionId": session_id,
                            "target_kind": target_kind,
                            "target_id": target_id,
                        }),
                        &device,
                    ),
                )
                .await;

                let mut done = false;
                let updated = this.update(cx, |this, cx| {
                    let still_same = this
                        .wechat_qr
                        .as_ref()
                        .is_some_and(|s| s.session_id == session_id);
                    if !still_same {
                        done = true;
                        return;
                    }
                    match res {
                        Ok(st) => {
                            if let Some(qr) = &mut this.wechat_qr {
                                qr.status = st.status.clone();
                            }
                            if st.status == "confirmed" {
                                done = true;
                                this.wechat_qr = None;
                                this._wechat_poll_task = None;
                                this.status_note = Some(tf(
                                    "WeChat connected to {name}.",
                                    &[("name", this.target_name.clone())],
                                ));
                                this.load_overview(cx);
                            } else if st.status == "expired" {
                                done = true;
                                this._wechat_poll_task = None;
                            }
                        }
                        Err(err) => {
                            done = true;
                            this.error = Some(format!("{err:#}"));
                            this.wechat_qr = None;
                            this._wechat_poll_task = None;
                        }
                    }
                    cx.notify();
                });
                if updated.is_err() || done {
                    break;
                }
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(2))
                    .await;
            }
        });
        self._wechat_poll_task = Some(task);
    }

    fn cancel_wechat_login(&mut self, cx: &mut Context<Self>) {
        self.wechat_qr = None;
        self.wechat_starting = false;
        self._wechat_poll_task = None;
        cx.notify();
    }

    fn open_telegram_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_wechat_login(cx);
        self.confirm_disconnect = None;
        self.adding_telegram = true;
        self.error = None;
        self.status_note = None;
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("123456789:ABCdef… (@BotFather token)")
        });
        let sub = cx.subscribe(&input, |this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.error = None;
                cx.notify();
            }
        });
        self._tg_subs = vec![sub];
        self.tg_token_input = Some(input.clone());
        input.update(cx, |i, cx| i.focus(window, cx));
        cx.notify();
    }

    fn close_telegram_form(&mut self, cx: &mut Context<Self>) {
        self.adding_telegram = false;
        self.tg_token_input = None;
        self.tg_connecting = false;
        self._tg_subs.clear();
        cx.notify();
    }

    fn submit_telegram(&mut self, cx: &mut Context<Self>) {
        let token = self
            .tg_token_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_string())
            .unwrap_or_default();
        if token.is_empty() {
            self.error = Some(t("Paste the Telegram bot token from @BotFather.").into());
            cx.notify();
            return;
        }
        let device = self.device.clone();
        let target_kind = self.target_kind.clone();
        let target_id = self.target_id.clone();

        self.tg_connecting = true;
        self.error = None;
        self.status_note = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            #[derive(serde::Deserialize)]
            struct Resp {
                account: ImcAccount,
                #[serde(default)]
                link: Option<StartLink>,
                overview: ImcOverview,
            }
            let result = device_call::<Resp>(
                "imc.telegram_connect",
                with_device(
                    json!({
                        "botToken": token,
                        "target_kind": target_kind,
                        "target_id": target_id,
                    }),
                    &device,
                ),
            )
            .await;
            this.update(cx, |this, cx| {
                this.tg_connecting = false;
                match result {
                    Ok(resp) => {
                        if let Some(link) = resp.link {
                            this.tg_links.insert(resp.account.id.clone(), link.url);
                        }
                        this.overview = Some(resp.overview);
                        this.adding_telegram = false;
                        this.tg_token_input = None;
                        this._tg_subs.clear();
                        this.status_note = Some(tf(
                            "Telegram connected to {name}. Click Pair to authorize your chat.",
                            &[("name", this.target_name.clone())],
                        ));
                    }
                    Err(err) => {
                        this.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn save_binding(&mut self, input: SaveBindingInput, cx: &mut Context<Self>) {
        let device = self.device.clone();
        self.error = None;
        cx.spawn(async move |this, cx| {
            let params = serde_json::to_value(&input).unwrap_or_else(|_| json!({}));
            let result =
                device_call::<ImcOverview>("imc.save_binding", with_device(params, &device)).await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(overview) => {
                        this.overview = Some(overview);
                        this.error = None;
                    }
                    Err(err) => {
                        this.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn create_or_open_telegram_link(&mut self, account_id: String, cx: &mut Context<Self>) {
        if let Some(existing) = self.tg_links.get(&account_id).cloned() {
            cx.write_to_clipboard(ClipboardItem::new_string(existing.clone()));
            self.copied_link_account = Some(account_id);
            cx.open_url(&existing);
            cx.notify();
            return;
        }
        let device = self.device.clone();
        self.error = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<StartLink>(
                "imc.create_link",
                with_device(json!({ "account_id": account_id }), &device),
            )
            .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(link) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(link.url.clone()));
                        cx.open_url(&link.url);
                        this.tg_links.insert(account_id.clone(), link.url);
                        this.copied_link_account = Some(account_id);
                        this.status_note =
                            Some(t("Pairing link opened and copied — open or paste it in Telegram.").into());
                    }
                    Err(err) => {
                        this.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn disconnect_account(&mut self, account_id: String, cx: &mut Context<Self>) {
        let device = self.device.clone();
        self.confirm_disconnect = None;
        self.error = None;
        cx.spawn(async move |this, cx| {
            let result = device_call::<ImcOverview>(
                "imc.disconnect_account",
                with_device(json!({ "account_id": account_id }), &device),
            )
            .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(overview) => {
                        this.tg_links.remove(&account_id);
                        this.overview = Some(overview);
                        this.status_note = Some(t("IM channel disconnected.").into());
                    }
                    Err(err) => {
                        this.error = Some(format!("{err:#}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn bound_for_channel(&self, channel: &str) -> Option<(Option<ImcAccount>, ImcBinding)> {
        let overview = self.overview.as_ref()?;
        let binding = overview
            .bindings
            .iter()
            .find(|b| {
                b.channel == channel
                    && b.target_kind == self.target_kind
                    && b.target_id == self.target_id
            })?
            .clone();
        let account = overview
            .accounts
            .iter()
            .find(|a| a.id == binding.account_id)
            .cloned();
        Some((account, binding))
    }

    fn render_wechat_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let bound = self.bound_for_channel("wechat");

        let (subtitle, badge, account_id) = if let Some((acc, binding)) = bound {
            let handle = if !binding.label.is_empty() {
                binding.label.clone()
            } else {
                acc.as_ref()
                    .map(|a| a.external_id.clone())
                    .unwrap_or_else(|| binding.account_id.clone())
            };
            let status = acc.as_ref().map(|a| a.status.as_str()).unwrap_or("active");
            let badge = match status {
                "expired" => (theme.warning, t("Expired").to_string()),
                _ => (theme.success, t("Connected").to_string()),
            };
            (handle, Some(badge), Some(binding.account_id))
        } else {
            (
                t("Personal WeChat via QR scan").to_string(),
                None,
                None,
            )
        };

        let confirming = account_id
            .as_deref()
            .is_some_and(|id| self.confirm_disconnect.as_deref() == Some(id));

        let right_controls: AnyElement = if let Some(acc_id) = account_id.clone() {
            Button::new("bot-imc-wechat-ask-del")
                .ghost()
                .small()
                .app_icon(IconName::Trash)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.confirm_disconnect = Some(acc_id.clone());
                    cx.notify();
                }))
                .app_tooltip(t("Disconnect"))
                .into_any_element()
        } else if self.wechat_qr.is_some() {
            Button::new("bot-imc-wechat-cancel")
                .ghost()
                .small()
                .app_label(t("Cancel"))
                .on_click(cx.listener(|this, _, _, cx| this.cancel_wechat_login(cx)))
                .into_any_element()
        } else {
            Button::new("bot-imc-wechat-connect")
                .outline()
                .small()
                .disabled(self.wechat_starting)
                .app_label(if self.wechat_starting {
                    t("Loading…")
                } else {
                    t("Connect")
                })
                .on_click(cx.listener(|this, _, _, cx| this.start_wechat_login(cx)))
                .into_any_element()
        };

        let mut card = div()
            .px_3p5()
            .py_3()
            .rounded(px(12.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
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
                            .child(channel_tile("wechat", px(36.), px(22.), cx))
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
                                                    .child("WeChat"),
                                            )
                                            .when_some(badge, |el, (color, text)| {
                                                el.child(
                                                    div()
                                                        .px_1p5()
                                                        .py(px(1.))
                                                        .rounded_full()
                                                        .bg(color.opacity(0.12))
                                                        .text_size(rems(0.72))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(color)
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(4.))
                                                        .child(div().size(px(5.)).rounded_full().bg(color))
                                                        .child(text),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(rems(0.80))
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child(subtitle),
                                    ),
                            ),
                    )
                    .child(div().flex_none().child(right_controls)),
            );

        if let Some(qr) = &self.wechat_qr {
            let status_text = match qr.status.as_str() {
                "scaned" => t("Scanned — please confirm on your phone…"),
                "expired" => t("QR code expired. Cancel and click Connect again."),
                "confirmed" => t("Connected!"),
                _ => t("Open WeChat and scan this QR code to bind this bot."),
            };
            card = card.child(
                div()
                    .pt_3()
                    .border_t_1()
                    .border_color(theme.border.opacity(0.6))
                    .flex()
                    .items_center()
                    .gap_4()
                    .when_some(qr.qr_image.clone(), |el, image| {
                        el.child(
                            div()
                                .p_2()
                                .rounded_lg()
                                .bg(gpui_kit::white())
                                .border_1()
                                .border_color(theme.border)
                                .child(img(image).size(px(136.)).object_fit(ObjectFit::Contain)),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(TEXT)
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(t("Scan with WeChat")),
                            )
                            .child(
                                div()
                                    .text_size(rems(0.82))
                                    .text_color(theme.muted_foreground)
                                    .child(status_text),
                            ),
                    ),
            );
        }

        if confirming && let Some(acc_id) = account_id {
            card = card.child(self.render_disconnect_confirm("wechat", acc_id, cx));
        }

        card.into_any_element()
    }

    fn render_telegram_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let bound = self.bound_for_channel("telegram");

        let (subtitle, badge, account_id, binding_opt) = if let Some((acc, binding)) = bound {
            let handle = if !binding.label.is_empty() {
                binding.label.clone()
            } else {
                acc.as_ref()
                    .map(|a| a.external_id.clone())
                    .unwrap_or_else(|| binding.account_id.clone())
            };
            let status = acc.as_ref().map(|a| a.status.as_str()).unwrap_or("active");
            let paired = !binding.allowed_senders.is_empty();
            let badge = if status == "expired" {
                (theme.warning, t("Expired").to_string())
            } else if binding.owner_only && !paired {
                (theme.warning, t("Needs pairing").to_string())
            } else if paired {
                (theme.success, t("Paired").to_string())
            } else {
                (theme.success, t("Connected").to_string())
            };
            (handle, Some(badge), Some(binding.account_id.clone()), Some(binding))
        } else {
            (
                t("Telegram bot via @BotFather token").to_string(),
                None,
                None,
                None,
            )
        };

        let confirming = account_id
            .as_deref()
            .is_some_and(|id| self.confirm_disconnect.as_deref() == Some(id));

        let right_controls: AnyElement = if let Some(binding) = binding_opt {
            let paired = !binding.allowed_senders.is_empty();
            let needs_pairing = binding.owner_only && !paired;
            let copied = self.copied_link_account.as_deref() == Some(binding.account_id.as_str());
            let acc_for_link = binding.account_id.clone();
            let acc_for_del = binding.account_id.clone();

            let dialog_weak = cx.entity().downgrade();
            let owner_only = binding.owner_only;
            let base_input = SaveBindingInput {
                account_id: binding.account_id.clone(),
                channel: binding.channel.clone(),
                label: subtitle.clone(),
                target_id: binding.target_id.clone(),
                target_kind: binding.target_kind.clone(),
                owner_only,
                enabled: binding.enabled,
            };
            let access_selector = Button::new("bot-imc-tg-access")
                .outline()
                .small()
                .app_label(if owner_only {
                    t("Owner only")
                } else {
                    t("Anyone")
                })
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    let mut owner_input = base_input.clone();
                    owner_input.owner_only = true;
                    let mut anyone_input = base_input.clone();
                    anyone_input.owner_only = false;
                    let weak1 = dialog_weak.clone();
                    let weak2 = dialog_weak.clone();
                    menu.item(
                        crate::style::menu_item(t("Owner only"))
                            .checked(owner_only)
                            .on_click(move |_, _, cx| {
                                let input = owner_input.clone();
                                weak1
                                    .update(cx, |this, cx| this.save_binding(input, cx))
                                    .ok();
                            }),
                    )
                    .item(
                        crate::style::menu_item(t("Anyone"))
                            .checked(!owner_only)
                            .on_click(move |_, _, cx| {
                                let input = anyone_input.clone();
                                weak2
                                    .update(cx, |this, cx| this.save_binding(input, cx))
                                    .ok();
                            }),
                    )
                });

            div()
                .flex()
                .items_center()
                .gap_1p5()
                .when(needs_pairing, |el| {
                    el.child(
                        Button::new("bot-imc-tg-pair")
                            .primary()
                            .small()
                            .app_label(if copied { t("Copied") } else { t("Pair") })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.create_or_open_telegram_link(acc_for_link.clone(), cx);
                            })),
                    )
                })
                .child(access_selector)
                .child(
                    Button::new("bot-imc-tg-ask-del")
                        .ghost()
                        .small()
                        .app_icon(IconName::Trash)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.confirm_disconnect = Some(acc_for_del.clone());
                            cx.notify();
                        }))
                        .app_tooltip(t("Disconnect")),
                )
                .into_any_element()
        } else if self.adding_telegram {
            Button::new("bot-imc-tg-cancel-top")
                .ghost()
                .small()
                .app_label(t("Cancel"))
                .on_click(cx.listener(|this, _, _, cx| this.close_telegram_form(cx)))
                .into_any_element()
        } else {
            Button::new("bot-imc-tg-connect")
                .outline()
                .small()
                .app_label(t("Connect"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_telegram_form(window, cx);
                }))
                .into_any_element()
        };

        let mut card = div()
            .px_3p5()
            .py_3()
            .rounded(px(12.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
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
                            .child(channel_tile("telegram", px(36.), px(22.), cx))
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
                                                    .child("Telegram"),
                                            )
                                            .when_some(badge, |el, (color, text)| {
                                                el.child(
                                                    div()
                                                        .px_1p5()
                                                        .py(px(1.))
                                                        .rounded_full()
                                                        .bg(color.opacity(0.12))
                                                        .text_size(rems(0.72))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(color)
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(4.))
                                                        .child(div().size(px(5.)).rounded_full().bg(color))
                                                        .child(text),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(rems(0.80))
                                            .text_color(theme.muted_foreground)
                                            .truncate()
                                            .child(subtitle),
                                    ),
                            ),
                    )
                    .child(div().flex_none().child(right_controls)),
            );

        if self.adding_telegram
            && let Some(token_input) = self.tg_token_input.clone()
        {
            card = card.child(
                div()
                    .pt_3()
                    .border_t_1()
                    .border_color(theme.border.opacity(0.6))
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(
                        div()
                            .text_size(rems(0.82))
                            .text_color(theme.muted_foreground)
                            .child(t("Paste the bot token from @BotFather in Telegram:")),
                    )
                    .child(Input::new(&token_input).text_size(TEXT))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("bot-imc-tg-cancel")
                                    .ghost()
                                    .small()
                                    .app_label(t("Cancel"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_telegram_form(cx);
                                    })),
                            )
                            .child(
                                Button::new("bot-imc-tg-submit")
                                    .primary()
                                    .small()
                                    .disabled(self.tg_connecting)
                                    .app_label(if self.tg_connecting {
                                        t("Connecting…")
                                    } else {
                                        t("Connect")
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.submit_telegram(cx);
                                    })),
                            ),
                    ),
            );
        }

        if confirming && let Some(acc_id) = account_id {
            card = card.child(self.render_disconnect_confirm("telegram", acc_id, cx));
        }

        card.into_any_element()
    }

    fn render_disconnect_confirm(
        &self,
        key: &'static str,
        account_id: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        div()
            .pt_2p5()
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .text_size(rems(0.82))
                    .text_color(theme.muted_foreground)
                    .child(t("Disconnect this channel from this bot?")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Button::new(SharedString::from(format!("bot-imc-cancel-del-{key}")))
                            .ghost()
                            .small()
                            .app_label(t("Cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_disconnect = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("bot-imc-confirm-del-{key}")))
                            .primary()
                            .small()
                            .app_label(t("Disconnect"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.disconnect_account(account_id.clone(), cx);
                            })),
                    ),
            )
            .into_any_element()
    }
}

impl Render for ImChannelDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let overview = self.overview.clone();
        let cfg = overview.as_ref().map(|o| o.config.clone()).unwrap_or_default();

        let mut root = div().flex().flex_col().gap_3();

        root = root.child(
            div()
                .text_size(rems(0.84))
                .text_color(theme.muted_foreground)
                .child(tf(
                    "Connect messaging channels directly to {name}. Messages stay in sync with this chat.",
                    &[("name", self.target_name.clone())],
                )),
        );

        if let Some(err) = self.error.clone() {
            root = root.child(
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.danger.opacity(0.4))
                    .bg(theme.danger.opacity(0.08))
                    .text_size(rems(0.82))
                    .text_color(theme.danger)
                    .child(err),
            );
        }

        if let Some(note) = self.status_note.clone() {
            root = root.child(
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.4))
                    .text_size(rems(0.82))
                    .text_color(theme.foreground)
                    .child(note),
            );
        }

        if overview.is_none() && self.loading {
            return root.child(
                div()
                    .py_4()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Loading…")),
            );
        }

        if !cfg.binary_found {
            return root.child(
                div()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.3))
                    .text_size(rems(0.84))
                    .text_color(theme.muted_foreground)
                    .child("Local `imc` sidecar binary not found. Place `imc` in ~/.codeany/bin/imc (or set CODEANY_IMC_BIN)."),
            );
        }

        root = root
            .child(self.render_wechat_card(cx))
            .child(self.render_telegram_card(cx));

        root.mt(layout::SPACE_1)
    }
}
