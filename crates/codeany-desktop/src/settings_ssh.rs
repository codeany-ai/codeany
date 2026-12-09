//! Settings → Devices → SSH servers: the servers agents run on over SSH
//! (see `crate::ssh`), and the form one is added, changed and tested in,
//! like Termany's SSH connections.

use super::*;
use crate::agl_bridge::ConnState;
use crate::ssh::{Auth, Server};

/// How the form's last connection test went.
enum Test {
    None,
    Running,
    /// What the server runs, as `uname -sm` says.
    Connected(String),
    Failed(String),
}

/// The server being added or changed, with its inputs.
pub(super) struct SshForm {
    /// The server being changed; `None` while adding one.
    id: Option<String>,
    name: Entity<InputState>,
    /// `host` or `user@host`.
    host: Entity<InputState>,
    port: Entity<InputState>,
    auth: Auth,
    password: Entity<InputState>,
    identity_file: Entity<InputState>,
    test: Test,
    /// Tells a test's answer apart from one for what the form said before.
    edits: u64,
    saving: bool,
    last_ready: bool,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl SshForm {
    /// The server the form describes, when it says enough to connect.
    fn server(&self, cx: &App) -> Option<Server> {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let name = text(&self.name);
        let typed = text(&self.host);
        // `user@host`: the user is what comes before the last `@`.
        let (user, host) = match typed.rfind('@') {
            Some(at) if at > 0 => (Some(typed[..at].to_string()), typed[at + 1..].to_string()),
            _ => (None, typed),
        };
        let port = match text(&self.port).as_str() {
            "" => None,
            port => Some(port.parse::<u16>().ok().filter(|p| *p > 0)?),
        };
        // A password is taken as typed: its spaces are part of it.
        let password = self.password.read(cx).value().to_string();
        let identity_file = text(&self.identity_file);
        let ready = !name.is_empty()
            && !host.is_empty()
            && match self.auth {
                Auth::Default => true,
                Auth::Password => !password.is_empty(),
                Auth::Identity => !identity_file.is_empty(),
            };
        ready.then(|| Server {
            id: self.id.clone().unwrap_or_default(),
            name,
            host,
            user,
            port,
            auth: self.auth,
            identity_file: (self.auth == Auth::Identity).then_some(identity_file),
            password: (self.auth == Auth::Password).then_some(password),
            // Kept as it was by `ssh::save`.
            core: false,
        })
    }
}

impl Settings {
    /// Open the form: on `server` to change it, empty to add one.
    fn open_ssh_form(&mut self, server: Option<Server>, window: &mut Window, cx: &mut Context<Self>) {
        let input = |value: String, placeholder: &'static str, masked: bool, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder(placeholder).masked(masked);
                input.set_value(value, window, cx);
                input
            })
        };
        let s = server.clone().unwrap_or_default();
        let name = input(s.name.clone(), "", false, window, cx);
        let host = input(if s.host.is_empty() { String::new() } else { s.destination() }, t("host.com or user@host.com"), false, window, cx);
        let port = input(s.port.map(|p| p.to_string()).unwrap_or_default(), "22", false, window, cx);
        let password = input(s.password.clone().unwrap_or_default(), "", true, window, cx);
        let identity_file = input(s.identity_file.clone().unwrap_or_default(), "~/.ssh/id_ed25519", false, window, cx);
        // A test says nothing about what was typed since; Enter is Done.
        let subscriptions = [&name, &host, &port, &password, &identity_file]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => this.ssh_form_edited(cx),
                    InputEvent::PressEnter { .. } => this.save_ssh_form(cx),
                    _ => {}
                })
            })
            .collect();
        name.update(cx, |input, cx| input.focus(window, cx));
        let mut form = SshForm {
            id: server.map(|s| s.id),
            name,
            host,
            port,
            auth: s.auth,
            password,
            identity_file,
            test: Test::None,
            edits: 0,
            saving: false,
            last_ready: false,
            error: None,
            _subscriptions: subscriptions,
        };
        form.last_ready = form.server(cx).is_some();
        self.ssh_form = Some(form);
        self.ssh_error = None;
        cx.notify();
    }

    fn ssh_form_edited(&mut self, cx: &mut Context<Self>) {
        let ready = self.ssh_form.as_ref().is_some_and(|form| form.server(cx).is_some());
        if let Some(form) = &mut self.ssh_form {
            form.edits += 1;
            let had_test = !matches!(form.test, Test::None);
            form.test = Test::None;
            let had_error = form.error.take().is_some();
            let ready_changed = ready != form.last_ready;
            form.last_ready = ready;
            if had_test || had_error || ready_changed {
                cx.notify();
            }
        }
    }

    fn test_ssh_form(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.ssh_form else { return };
        let Some(server) = form.server(cx) else { return };
        form.test = Test::Running;
        form.error = None;
        let edits = form.edits;
        let test = device_call::<String>("devices.ssh_test", json!(server));
        cx.spawn(async move |this, cx| {
            let result = test.await;
            this.update(cx, |this, cx| {
                if let Some(form) = this.ssh_form.as_mut().filter(|form| form.edits == edits) {
                    form.test = match result {
                        Ok(system) => Test::Connected(system),
                        Err(err) => Test::Failed(format!("{err:#}")),
                    };
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Save what the form says, and connect to the server so that the list
    /// says how it is.
    fn save_ssh_form(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &mut self.ssh_form else { return };
        if form.saving { return; }
        let Some(server) = form.server(cx) else { return };
        let name = form.name.entity_id();
        form.saving = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = device_call::<()>("devices.ssh_save", json!(server)).await;
            this.update(cx, |this, cx| {
                let current = this.ssh_form.as_mut().filter(|f| f.name.entity_id() == name);
                match (result, current) {
                    (Ok(()), current) => {
                        if current.is_some() { this.ssh_form = None; }
                        this.ssh_servers_changed(cx);
                    }
                    (Err(err), Some(form)) => {
                        form.saving = false;
                        form.error = Some(err.to_string());
                    }
                    (Err(err), None) => this.ssh_error = Some(err.to_string()),
                }
                cx.notify();
            }).ok();
        }).detach();
    }

    fn remove_ssh_server(&mut self, id: &str, cx: &mut Context<Self>) {
        let id = id.to_owned();
        cx.spawn(async move |this, cx| {
            let result = device_call::<()>("devices.ssh_remove", json!({ "id": id })).await;
            this.update(cx, |this, cx| {
                if result.is_ok() && this.ssh_form.as_ref().is_some_and(|form| form.id.as_ref() == Some(&id)) {
                    this.ssh_form = None;
                }
                this.ssh_error = result.err().map(|e| e.to_string());
                this.ssh_servers_changed(cx);
            }).ok();
        }).detach();
    }

    /// The device menus list the servers too.
    fn ssh_servers_changed(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.agent_panel.upgrade() {
            panel.update(cx, |panel, cx| panel.refresh_hosts(cx));
        }
        cx.notify();
    }

    pub(super) fn refresh_ssh_servers(&mut self, cx: &mut Context<Self>) {
        if self.measuring {
            return;
        }
        self.measuring = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let _ = device_call::<()>("devices.ssh_measure", json!({})).await;
            let state = device_call::<desktop_devices::State>("devices.state", json!({})).await;
            this.update(cx, |this, cx| {
                this.measuring = false;
                match state {
                    Ok(state) => this.device_state = Some(state),
                    Err(err) => this.ssh_error = Some(err.to_string()),
                }
                this.ssh_servers_changed(cx);
                this.load_devices(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn render_ssh_servers(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let adding = self.ssh_form.as_ref().is_some_and(|form| form.id.is_none());
        let servers = crate::ssh::servers();
        let measuring = self.measuring;
        let mut section = div().child(Self::tab_toolbar(
            t("Connect a server over SSH. CodeAny installs its background service automatically and shares it with your account when signed in.").into(),
            None,
            cx,
        ));
        if let Some(error) = self.ssh_error.clone() {
            section = section.child(Self::error_banner(error, cx));
        }

        let header = div()
            .mt_2()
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
                    .child(tf("Connected servers ({n})", &[("n", servers.len().to_string())])),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("refresh-ssh-servers")
                            .outline()
                            .app_icon(IconName::RefreshCw)
                            .app_label(if measuring { t("Refreshing…") } else { t("Refresh") })
                            .disabled(measuring)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_ssh_servers(cx))),
                    )
                    .child(
                        Button::new("add-ssh-server")
                            .outline()
                            .app_icon(IconName::Plus)
                            .app_label(t("Add"))
                            .disabled(self.ssh_form.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.open_ssh_form(None, window, cx))),
                    ),
            );
        section = section.child(header);

        if adding {
            section = section.child(self.render_ssh_form(cx));
        }

        let editing = self.ssh_form.as_ref().and_then(|form| form.id.clone());
        if servers.is_empty() {
            if !adding {
                let empty = div()
                    .py_3()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("No servers connected via SSH yet. Click Add to configure an SSH connection and it will appear here."));
                section = section.child(Self::card(empty, cx));
            }
            return section.into_any_element();
        }
        let mut list = div().flex().flex_col();
        for (ix, server) in servers.into_iter().enumerate() {
            if editing.as_deref() == Some(server.id.as_str()) {
                list = list.child(div().py_2().child(self.render_ssh_form(cx)));
                continue;
            }
            let conn_state = self
                .device_state
                .as_ref()
                .and_then(|s| s.ssh_connections.get(&server.id))
                .cloned();
            let ssh_meta = self
                .device_state
                .as_ref()
                .and_then(|s| s.ssh_meta.get(&server.id))
                .cloned();
            let connected = matches!(conn_state, Some(ConnState::Connected))
                || (conn_state.is_none() && ssh_meta.as_ref().is_some_and(|m| m.version.is_some() || m.rtt_ms.is_some()));
            let (color, status, error): (Hsla, Option<&'static str>, Option<String>) = match conn_state {
                Some(ConnState::Connected) => (theme.success, None, None),
                Some(ConnState::Failed(message)) => (theme.danger, Some(t("connection failed")), Some(message)),
                Some(ConnState::Connecting) => (theme.warning, Some(t("Connecting…")), None),
                None if connected => (theme.success, None, None),
                None => (theme.muted_foreground.opacity(0.4), None, None),
            };
            let mut detail = vec![server.address()];
            if let Some(version) = ssh_meta.as_ref().and_then(|m| m.version.as_deref()) {
                detail.push(format!("v{version}"));
            }
            let rtt_badge = ssh_meta.as_ref().and_then(|m| m.rtt_ms).map(|ms| format!("SSH {ms} ms"));
            let machine_id = server.machine();
            let target_version = self
                .latest_server_version
                .as_deref()
                .unwrap_or(env!("CARGO_PKG_VERSION"));
            let update_available = connected
                && ssh_meta.as_ref().is_some_and(|m| m.self_update)
                && ssh_meta
                    .as_ref()
                    .and_then(|m| m.version.as_deref())
                    .is_some_and(|v| crate::server_updater::newer(target_version, v));
            let mut update_error = None;
            let remote_update: Option<AnyElement> = match self.remote_updates.get(&machine_id).cloned() {
                Some(RemoteUpdateState::Updating) => Some(
                    Button::new(("update-ssh-server", ix))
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
                    let id = machine_id.clone();
                    Some(
                        Button::new(("update-ssh-server", ix))
                            .outline()
                            .app_icon(IconName::RefreshCw)
                            .app_label(t("Retry update"))
                            .on_click(cx.listener(move |this, _, _, cx| this.update_remote_device(id.clone(), cx)))
                            .into_any_element(),
                    )
                }
                None if update_available => {
                    let id = machine_id.clone();
                    Some(
                        Button::new(("update-ssh-server", ix))
                            .outline()
                            .app_icon(IconName::RefreshCw)
                            .app_label(tf("Update to v{version}", &[("version", target_version.to_string())]))
                            .on_click(cx.listener(move |this, _, _, cx| this.update_remote_device(id.clone(), cx)))
                            .into_any_element(),
                    )
                }
                None => None,
            };
            let (edit, ask, remove) = (server.clone(), server.id.clone(), server.id.clone());
            let (actions, confirmation) = if self.confirm == Some(Confirm::RemoveSsh(server.id.clone())) {
                let confirmation = self.confirm_row(
                    ix,
                    tf(if server.core {
                        "Remove the SSH connection to {name}? CodeAny and its data stay on the server."
                    } else {
                        "Delete {name}? Its workspace and conversations stay on this machine, read-only, until you delete the workspace. What CodeAny installed on the server stays there."
                    }, &[("name", server.name.clone())]),
                    cx.listener(move |this, _, _, cx| {
                        this.confirm = None;
                        this.remove_ssh_server(&remove, cx);
                    }),
                    cx,
                );
                (None, Some(confirmation))
            } else {
                let actions = div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new(("edit-ssh-server", ix))
                            .ghost()
                            .app_icon(IconName::Pencil)
                            .on_click(cx.listener(move |this, _, window, cx| this.open_ssh_form(Some(edit.clone()), window, cx)))
                            .app_tooltip(t("Edit connection")),
                    )
                    .child(
                        Button::new(("remove-ssh-server", ix))
                            .ghost()
                            .app_icon(IconName::Trash)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm = Some(Confirm::RemoveSsh(ask.clone()));
                                cx.notify();
                            }))
                            .app_tooltip(t("Delete connection")),
                    );
                (Some(actions), None)
            };
            list = list.child(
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
                            .child(Self::status_dot(color))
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
                                            .child(div().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(server.name.clone()))
                                            .when_some(status, |this, status| {
                                                this.child(div().text_size(TEXT).text_color(theme.muted_foreground).child(status))
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_2()
                                            .text_size(TEXT)
                                            .text_color(theme.muted_foreground)
                                            .child(detail.join(" · "))
                                            .when_some(rtt_badge, |this, badge| {
                                                this.child(
                                                    div()
                                                        .px_1p5()
                                                        .rounded_md()
                                                        .bg(theme.secondary)
                                                        .text_color(theme.foreground)
                                                        .child(badge),
                                                )
                                            }),
                                    )
                                    .when_some(error, |this, error| {
                                        this.child(div().text_size(TEXT).text_color(theme.danger).child(error))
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
                    .when_some(confirmation, |this, confirmation| this.child(confirmation)),
            );
        }
        section.child(Self::card(list, cx)).into_any_element()
    }

    fn render_ssh_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(form) = &self.ssh_form else { return div().into_any_element() };
        let ready = !form.saving && form.server(cx).is_some();
        let testing = matches!(form.test, Test::Running);
        let label = |text: &'static str| div().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(t(text));
        let field = |text: &'static str, input: &Entity<InputState>| {
            div().flex().flex_col().gap_1().child(label(text)).child(Input::new(input).disabled(form.saving).text_size(TEXT))
        };
        let muted = |text: &'static str| div().text_size(TEXT).text_color(theme.muted_foreground).child(t(text));

        let auth = form.auth;
        let choices = [(Auth::Default, "Automatic"), (Auth::Password, "Password"), (Auth::Identity, "Identity file")];
        let picker = div().flex().items_center().gap_1().children(choices.into_iter().enumerate().map(|(ix, (choice, name))| {
            let button = Button::new(("ssh-auth", ix)).disabled(form.saving).app_label(t(name));
            div().flex_1().child(if choice == auth { button.primary() } else { button.outline() }.w_full().on_click(cx.listener(
                move |this, _, _, cx| {
                    if let Some(form) = &mut this.ssh_form {
                        form.auth = choice;
                    }
                    this.ssh_form_edited(cx);
                },
            )))
        }));
        let mut authentication = div().flex().flex_col().gap_2().child(label("Authentication")).child(picker);
        authentication = match auth {
            Auth::Default => authentication.child(muted("Use the SSH agent and standard OpenSSH authentication.")),
            Auth::Password => authentication
                .child(Input::new(&form.password).disabled(form.saving).text_size(TEXT))
                .child(muted(
                    "CodeAny signs in by itself whenever it connects, so the password is saved on this machine, in a file only you can read.",
                )),
            Auth::Identity => authentication
                .child(Input::new(&form.identity_file).disabled(form.saving).text_size(TEXT))
                .child(muted("Use only this private-key file. A key with a passphrase must be in your SSH agent.")),
        };

        let (color, status): (Hsla, String) = match (&form.error, &form.test) {
            (Some(error), _) => (theme.danger, error.clone()),
            (None, Test::None) => (theme.muted_foreground, String::new()),
            (None, Test::Running) => (theme.muted_foreground, t("Testing…").into()),
            (None, Test::Connected(system)) => {
                (theme.success, tf("Connection successful ({system})", &[("system", system.clone())]))
            }
            (None, Test::Failed(error)) => (theme.danger, error.clone()),
        };
        div()
            .my_2()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.4))
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_size(TEXT).font_weight(FontWeight::SEMIBOLD).child(if form.id.is_some() {
                t("Edit SSH connection")
            } else {
                t("Add SSH connection")
            }))
            .child(field("Display name", &form.name))
            .child(field("Host", &form.host))
            .child(field("SSH port (optional)", &form.port))
            .child(authentication)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().text_size(TEXT).text_color(color).child(status))
                    .child(
                        Button::new("test-ssh-server")
                            .outline()
                            .app_label(if testing { t("Testing…") } else { t("Test connection") })
                            .disabled(testing || !ready)
                            .on_click(cx.listener(|this, _, _, cx| this.test_ssh_form(cx))),
                    )
                    .child(Button::new("cancel-ssh-server").ghost().app_label(t("Cancel")).on_click(cx.listener(|this, _, _, cx| {
                        this.ssh_form = None;
                        cx.notify();
                    })))
                    .child(
                        Button::new("save-ssh-server")
                            .primary()
                            .app_label(t("Done"))
                            .disabled(!ready)
                            .on_click(cx.listener(|this, _, _, cx| this.save_ssh_form(cx))),
                    ),
            )
            .into_any_element()
    }
}
