use super::*;
use crate::script_connect::{Platform, ScriptCommand};

pub(super) enum CopyState {
    Requesting(Platform),
    Copied { platform: Platform, expires_at: i64 },
}

impl Settings {
    fn copy_server_command(&mut self, platform: Platform, cx: &mut Context<Self>) {
        let Some(account) = self.device_state.as_ref().and_then(|s| s.account.as_ref()) else { return };
        if matches!(self.script_copy, Some(CopyState::Requesting(_))) { return; }
        let device_id = account.device_id.clone();
        self.script_copy = Some(CopyState::Requesting(platform));
        self.device_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = device_call::<ScriptCommand>("devices.script_command", json!({ "platform": platform })).await;
            this.update(cx, |this, cx| {
                let account = this.device_state.as_ref().and_then(|s| s.account.as_ref());
                if !account.is_some_and(|s| s.device_id == device_id) {
                    return;
                }
                this.script_copy = None;
                if this.section == Section::Devices && this.device_tab == DeviceTab::Script {
                    match result {
                        Ok(result) => {
                            cx.write_to_clipboard(ClipboardItem::new_string(result.command));
                            this.script_copy = Some(CopyState::Copied { platform, expires_at: result.expires_at });
                        }
                        Err(err) => this.device_error = Some(err.to_string()),
                    }
                }
                cx.notify();
            }).ok();
        }).detach();
    }

    pub(super) fn render_script_connection(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(state) = self.device_state.as_ref() else {
            return Self::tab_toolbar(t("Loading…").into(), None, cx).into_any_element();
        };
        if state.account.is_none() {
            let pending = state.login == remote::Login::Pending;
            let hint = if pending {
                t("Waiting for you to approve in the browser…")
            } else {
                t("Sign in to connect a server through the CodeAny cloud relay.")
            };
            return Self::tab_toolbar(
                hint.into(),
                Button::new("script-sign-in")
                    .primary()
                    .app_label(if pending { t("Open the browser again") } else { t("Sign in with codeany.ai") })
                    .on_click(cx.listener(|this, _, _, cx| this.sign_in_browser(cx))),
                cx,
            ).into_any_element();
        }

        let mut section = div().child(Self::tab_toolbar(
            t("Run the command on your server to install CodeAny and connect it to your account through the cloud relay.").into(),
            None, cx,
        ));
        let mut commands = div();
        for (platform, id, label) in [
            (Platform::Unix, "copy-unix-script", "Linux / macOS"),
            (Platform::Windows, "copy-windows-script", "Windows (PowerShell)"),
        ] {
            let button_text = match self.script_copy {
                Some(CopyState::Requesting(p)) if p == platform => "Generating…",
                Some(CopyState::Copied { platform: p, .. }) if p == platform => "Copy new command",
                _ => "Copy command",
            };
            let button = Button::new(id)
                .outline()
                .app_icon(IconName::Copy)
                .app_label(t(button_text))
                .disabled(matches!(self.script_copy, Some(CopyState::Requesting(_))))
                .on_click(cx.listener(move |this, _, _, cx| this.copy_server_command(platform, cx)));
            commands = commands.child(Self::row(label, None, button.into_any_element(), cx));
        }
        section = section.child(Self::card(commands, cx));
        if let Some(CopyState::Copied { expires_at, .. }) = self.script_copy {
            let deadline = chrono::DateTime::from_timestamp(expires_at, 0)
                .filter(|at| *at > chrono::Utc::now());
            let message = match deadline {
                Some(at) => tf("Command copied. Run it on the server before {time}.", &[
                    ("time", at.with_timezone(&chrono::Local).format("%H:%M:%S").to_string()),
                ]),
                None => t("This command has expired. Copy a new one to connect a server.").into(),
            };
            section = section.child(div().mt_3().text_size(TEXT).child(message));
        }
        section.child(Self::tab_toolbar(
            t("Each command connects one server. Select the server when adding a workspace to run its agents.").into(),
            Button::new("script-shared-devices")
                .outline()
                .app_label(t("View shared devices"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.device_tab = DeviceTab::Clients;
                    this.load_devices(cx);
                    cx.notify();
                })),
            cx,
        )).into_any_element()
    }
}
