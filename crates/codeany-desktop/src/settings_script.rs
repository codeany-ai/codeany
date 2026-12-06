use super::*;
use crate::script_connect::Platform;

pub(super) struct CopyState {
    seq: u64,
}

const TABS: [(Platform, &str, &str); 3] = [
    (Platform::Unix, "script-tab-unix", "Linux / macOS"),
    (Platform::Windows, "script-tab-windows", "Windows (PowerShell)"),
    (Platform::Agent, "script-tab-agent", "Agent prompt"),
];

impl Settings {
    fn copy_script_command(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        let seq = self.script_copy.as_ref().map_or(1, |s| s.seq.wrapping_add(1));
        self.script_copy = Some(CopyState { seq });
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(2000)).await;
            this.update(cx, |this, cx| {
                if this.script_copy.as_ref().is_some_and(|s| s.seq == seq) {
                    this.script_copy = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn render_script_connection(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(state) = self.device_state.as_ref() else {
            return Self::tab_toolbar(t("Loading…").into(), None, cx).into_any_element();
        };
        if state.account.is_none() {
            let pending = state.login == remote::Login::Pending;
            let hint = if pending {
                t("Waiting for you to approve in the browser…")
            } else {
                t("Sign in to connect a server through your codeany.ai account.")
            };
            return Self::tab_toolbar(
                hint.into(),
                Button::new("script-sign-in")
                    .primary()
                    .app_label(if pending { t("Open the browser again") } else { t("Sign in with codeany.ai") })
                    .on_click(cx.listener(|this, _, _, cx| this.sign_in_browser(cx))),
                cx,
            )
            .into_any_element();
        }

        let platform = self.script_platform;
        let copied = self.script_copy.is_some();
        let command = crate::script_connect::command(platform);

        let tab_bar = div()
            .flex()
            .items_center()
            .gap(px(2.))
            .p(px(3.))
            .rounded_lg()
            .bg(theme.secondary.opacity(0.7))
            .children(TABS.into_iter().map(|(tab_platform, id, label)| {
                let selected = platform == tab_platform;
                div()
                    .id(id)
                    .px(px(10.))
                    .py(px(4.))
                    .rounded_md()
                    .border_1()
                    .border_color(if selected { theme.border.opacity(0.8) } else { gpui_kit::transparent_black() })
                    .when(selected, |this| this.bg(theme.background))
                    .text_size(TEXT)
                    .font_weight(if selected { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                    .text_color(if selected { theme.foreground } else { theme.muted_foreground })
                    .cursor_pointer()
                    .when(!selected, |this| this.hover(|this| this.text_color(theme.foreground)))
                    .child(t(label))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.script_platform != tab_platform {
                            this.script_platform = tab_platform;
                            this.script_copy = None;
                            cx.notify();
                        }
                    }))
            }));

        let copy_label = if copied {
            t("Copied")
        } else if platform == Platform::Agent {
            t("Copy prompt")
        } else {
            t("Copy command")
        };

        let copy_button = match &command {
            Ok(cmd) => {
                let text = cmd.command.clone();
                Some(
                    Button::new("copy-script-command")
                        .outline()
                        .app_icon(if copied { IconName::Check } else { IconName::Copy })
                        .app_label(copy_label)
                        .on_click(cx.listener(move |this, _, _, cx| this.copy_script_command(text.clone(), cx))),
                )
            }
            Err(_) => None,
        };

        let header = div()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(tab_bar)
            .children(copy_button);

        let body: AnyElement = match command {
            Ok(cmd) => {
                let is_agent = platform == Platform::Agent;
                let prompt_prefix = match platform {
                    Platform::Unix => Some("$"),
                    Platform::Windows => Some("PS>"),
                    Platform::Agent => None,
                };
                let hint = match (platform, copied) {
                    (Platform::Unix | Platform::Windows, true) => t(
                        "Command copied. Run it on your server and follow the prompt to sign in with the same codeany.ai account.",
                    ),
                    (Platform::Unix | Platform::Windows, false) => t(
                        "Run this command in your server's terminal to install CodeAny, start the background service, and sign in.",
                    ),
                    (Platform::Agent, true) => {
                        t("Prompt copied. Send it to an agent on the target machine to install and connect CodeAny.")
                    }
                    (Platform::Agent, false) => t(
                        "Send this prompt to an AI agent on the target machine. It will read the installation skill and walk you through signing in.",
                    ),
                };
                div()
                    .p_4()
                    .bg(theme.background.opacity(0.55))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .border_1()
                            .border_color(theme.border.opacity(0.7))
                            .bg(theme.secondary.opacity(0.35))
                            .flex()
                            .items_start()
                            .gap_2()
                            .when_some(prompt_prefix, |this, prefix| {
                                this.child(
                                    div()
                                        .flex_none()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_size(TEXT)
                                        .text_color(theme.muted_foreground)
                                        .child(prefix),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .when(!is_agent, |this| this.font_family(theme.mono_font_family.clone()))
                                    .text_size(TEXT)
                                    .text_color(theme.foreground)
                                    .child(gpui_kit::base::SelectableText::new(
                                        ("script-command-text", platform as usize),
                                        cmd.command,
                                    )),
                            ),
                    )
                    .child(div().text_size(TEXT).text_color(theme.muted_foreground).child(hint))
                    .into_any_element()
            }
            Err(err) => div().p_4().child(Self::error_banner(err.to_string(), cx)).into_any_element(),
        };

        let install_card = div()
            .mt_2()
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .overflow_hidden()
            .child(header)
            .child(body);

        let measuring = self.measuring;
        let script_servers: Option<Result<Vec<remote::Device>, String>> = self.devices.as_ref().map(|res| {
            res.as_ref().map(|devices| {
                let mut servers: Vec<remote::Device> = devices
                    .iter()
                    .filter(|d| !d.is_self && !d.ssh && d.server)
                    .cloned()
                    .collect();
                servers.sort_by(|a, b| {
                    (!a.online(), a.name.to_lowercase()).cmp(&(!b.online(), b.name.to_lowercase()))
                });
                servers
            }).map_err(Clone::clone)
        });
        let device_count = script_servers.as_ref().and_then(|res| res.as_ref().ok()).map_or(0, Vec::len);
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
                Button::new("refresh-script-devices")
                    .outline()
                    .app_icon(IconName::RefreshCw)
                    .app_label(if measuring { t("Measuring…") } else { t("Refresh") })
                    .disabled(measuring)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_now(cx))),
            );

        let devices_body: AnyElement = match script_servers {
            None => Self::card(
                div()
                    .py_3()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Loading…")),
                cx,
            )
            .into_any_element(),
            Some(Err(err)) => Self::error_banner(err, cx).into_any_element(),
            Some(Ok(servers)) => {
                if servers.is_empty() {
                    Self::card(
                        div()
                            .py_3()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(t(
                                "No script-connected devices yet. Run the command above on a server and sign in with the same codeany.ai account.",
                            )),
                        cx,
                    )
                    .into_any_element()
                } else {
                    Self::card(
                        div()
                            .flex()
                            .flex_col()
                            .children(servers.into_iter().enumerate().map(|(ix, device)| self.render_device(ix, device, cx))),
                        cx,
                    )
                    .into_any_element()
                }
            }
        };

        div()
            .child(Self::tab_toolbar(
                t("Run the command on your server or send the prompt to an agent there, then sign in with the same codeany.ai account.").into(),
                None,
                cx,
            ))
            .child(install_card)
            .child(devices_header)
            .child(devices_body)
            .into_any_element()
    }
}
