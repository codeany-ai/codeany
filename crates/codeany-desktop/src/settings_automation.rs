//! Settings → Multi-device sync → Browser & Computer:
//! Device-scoped controls for Browser Use (CodeAny Chrome Extension + Native
//! Host + Headless Chromium fallback + per-site allowlist), macOS Computer Use
//! (Accessibility / Screen Recording permissions + per-app allowlist), and
//! built-in CodeAny Skills / MCP linking.

use super::*;
use codeany_core::automation::Policy;
use serde_json::Value;

#[derive(Default)]
pub(super) struct AutomationState {
    pub(super) policy: Policy,
    pub(super) browser_status: Option<Value>,
    pub(super) computer_perms: Option<Value>,
    pub(super) loaded: bool,
    pub(super) loading: bool,
    pub(super) busy: bool,
    pub(super) note: Option<String>,
    pub(super) error: Option<String>,
}

impl AutomationState {
    pub(super) fn reset_for_device(&mut self) {
        *self = Self::default();
    }
}

impl Settings {
    pub(super) fn load_automation(&mut self, cx: &mut Context<Self>) {
        if self.automation.loading {
            return;
        }
        let target = self.automation_device.clone();
        self.automation.loading = true;
        self.automation.error = None;
        cx.spawn(async move |this, cx| {
            let target_bg = target.clone();
            let fetched = crate::agl_bridge::runtime()
                .spawn_blocking(move || {
                    let dev = target_bg.as_deref();
                    let policy_res = codeany_core::device_cli::call(dev, "automation.config", json!({}))
                        .and_then(|v| Ok(serde_json::from_value::<Policy>(v)?));
                    let browser_res = codeany_core::device_cli::call(dev, "browser.status", json!({}));
                    let computer_res = codeany_core::device_cli::call(
                        dev,
                        "computer.permissions",
                        json!({ "request": false }),
                    );
                    (policy_res, browser_res, computer_res)
                })
                .await;
            this.update(cx, |this, cx| {
                if this.automation_device != target {
                    return;
                }
                this.automation.loading = false;
                this.automation.loaded = true;
                match fetched {
                    Ok((policy_res, browser_res, computer_res)) => {
                        match policy_res {
                            Ok(policy) => this.automation.policy = policy,
                            Err(err) => {
                                if target.is_none() {
                                    this.automation.policy = codeany_core::automation::policy();
                                } else {
                                    this.automation.error = Some(format!("{err:#}"));
                                }
                            }
                        }
                        if let Ok(browser) = browser_res {
                            this.automation.browser_status = Some(browser);
                        } else if this.automation.error.is_none()
                            && let Err(err) = browser_res
                        {
                            this.automation.error = Some(format!("{err:#}"));
                        }
                        if let Ok(computer) = computer_res {
                            this.automation.computer_perms = Some(computer);
                        }
                    }
                    Err(err) => {
                        this.automation.error = Some(err.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn patch_automation(&mut self, patch: Value, note: Option<String>, cx: &mut Context<Self>) {
        let target = self.automation_device.clone();
        self.automation.busy = true;
        self.automation.error = None;
        self.automation.note = None;
        cx.spawn(async move |this, cx| {
            let target_bg = target.clone();
            let res = crate::agl_bridge::runtime()
                .spawn_blocking(move || {
                    codeany_core::device_cli::call(target_bg.as_deref(), "automation.config", patch)
                })
                .await;
            this.update(cx, |this, cx| {
                if this.automation_device != target {
                    return;
                }
                this.automation.busy = false;
                match res {
                    Ok(Ok(val)) => {
                        if let Ok(policy) = serde_json::from_value::<Policy>(val) {
                            this.automation.policy = policy;
                        }
                        this.automation.note = note;
                    }
                    Ok(Err(err)) => this.automation.error = Some(format!("{err:#}")),
                    Err(err) => this.automation.error = Some(err.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn install_browser_host(&mut self, cx: &mut Context<Self>) {
        let target = self.automation_device.clone();
        self.automation.busy = true;
        self.automation.error = None;
        self.automation.note = None;
        cx.spawn(async move |this, cx| {
            let target_bg = target.clone();
            let res = crate::agl_bridge::runtime()
                .spawn_blocking(move || {
                    codeany_core::device_cli::call(
                        target_bg.as_deref(),
                        "browser.install_host",
                        json!({ "extension_ids": [] }),
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                if this.automation_device != target {
                    return;
                }
                this.automation.busy = false;
                match res {
                    Ok(Ok(val)) => {
                        let count = val["installed"].as_array().map(|a| a.len()).unwrap_or(0);
                        let host = val["host_name"].as_str().unwrap_or("ai.codeany.browser");
                        this.automation.note = Some(format!(
                            "Registered Native Messaging host `{host}` for {count} browser profile(s)."
                        ));
                        this.load_automation(cx);
                    }
                    Ok(Err(err)) => this.automation.error = Some(format!("{err:#}")),
                    Err(err) => this.automation.error = Some(err.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn request_computer_permissions(&mut self, cx: &mut Context<Self>) {
        let target = self.automation_device.clone();
        self.automation.busy = true;
        self.automation.error = None;
        self.automation.note = None;
        cx.spawn(async move |this, cx| {
            let target_bg = target.clone();
            let res = crate::agl_bridge::runtime()
                .spawn_blocking(move || {
                    codeany_core::device_cli::call(
                        target_bg.as_deref(),
                        "computer.permissions",
                        json!({ "request": true }),
                    )
                })
                .await;
            this.update(cx, |this, cx| {
                if this.automation_device != target {
                    return;
                }
                this.automation.busy = false;
                match res {
                    Ok(Ok(val)) => {
                        this.automation.computer_perms = Some(val);
                        this.automation.note = Some(
                            "Checked macOS Accessibility & Screen Recording permissions. Grant them in System Settings if prompted.".into(),
                        );
                    }
                    Ok(Err(err)) => this.automation.error = Some(format!("{err:#}")),
                    Err(err) => this.automation.error = Some(err.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn link_builtin_skills(&mut self, cx: &mut Context<Self>) {
        self.automation.busy = true;
        self.automation.error = None;
        self.automation.note = None;
        cx.spawn(async move |this, cx| {
            let res = crate::agl_bridge::runtime()
                .spawn_blocking(|| {
                    let source = codeany_core::paths::skills_dir().join(codeany_skills::SKILL_NAME);
                    codeany_skills::sync_to(&source)?;
                    let user_home = codeany_core::paths::user_home();
                    let linked =
                        codeany_skills::link_to(&source, &user_home, codeany_skills::LinkTarget::Agents)?;
                    let first = linked
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| user_home.join(".agents").join("skills").join(codeany_skills::SKILL_NAME));
                    Ok::<_, anyhow::Error>(first)
                })
                .await;
            this.update(cx, |this, cx| {
                this.automation.busy = false;
                match res {
                    Ok(Ok(path)) => {
                        this.automation.note = Some(format!("Linked built-in CodeAny skill at {}", path.display()));
                    }
                    Ok(Err(err)) => this.automation.error = Some(format!("{err:#}")),
                    Err(err) => this.automation.error = Some(err.to_string()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn render_automation(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if !self.automation.loaded && !self.automation.loading && self.automation.error.is_none() {
            self.load_automation(cx);
        }
        let theme = cx.theme().clone();
        let is_remote = self.automation_device.is_some();
        let policy = self.automation.policy.clone();
        let browser = self.automation.browser_status.clone();
        let computer = self.automation.computer_perms.clone();
        let busy = self.automation.busy;

        let toolbar = div()
            .flex()
            .items_center()
            .justify_between()
            .mb_3()
            .child(
                div()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(if self.automation.loading && !self.automation.loaded {
                        t("Loading…")
                    } else {
                        t("Configure browser automation, desktop control, and built-in skills on the selected device.")
                    }),
            )
            .child(
                Button::new("refresh-automation")
                    .outline()
                    .small()
                    .disabled(self.automation.loading || busy)
                    .app_label(t("Refresh"))
                    .on_click(cx.listener(|this, _, _, cx| this.load_automation(cx))),
            );

        if self.automation.loading && !self.automation.loaded {
            return div()
                .flex()
                .flex_col()
                .child(self.device_heading("Browser & Computer", DeviceFilter::Automation, cx))
                .child(toolbar)
                .into_any_element();
        }

        let ext_connected = browser
            .as_ref()
            .is_some_and(|b| b["extension_connected"].as_bool().unwrap_or(false));
        let ext_label = if ext_connected {
            let b = browser.as_ref().and_then(|v| v["extension"]["browser"].as_str()).unwrap_or("chrome");
            let ver = browser
                .as_ref()
                .and_then(|v| v["extension"]["extension_version"].as_str())
                .unwrap_or("");
            format!("Connected ({b} {ver})")
        } else {
            "Not connected — load extensions/codeany-browser/dist/chrome-mv3 in Chrome and register host".into()
        };
        let headless_ok = browser
            .as_ref()
            .is_some_and(|b| b["headless_available"].as_bool().unwrap_or(false));
        let browser_hint = format!(
            "Extension: {ext_label} · Headless Chromium fallback: {}",
            if headless_ok { "ready" } else { "not detected" }
        );

        let comp_supported = computer
            .as_ref()
            .and_then(|c| c["supported"].as_bool())
            .unwrap_or(!is_remote && cfg!(target_os = "macos"));
        let ax_ok = computer
            .as_ref()
            .is_some_and(|c| c["accessibility"].as_bool().unwrap_or(false));
        let sr_ok = computer
            .as_ref()
            .is_some_and(|c| c["screen_recording"].as_bool().unwrap_or(false));
        let comp_hint = if comp_supported {
            format!(
                "Accessibility: {} · Screen Recording: {}",
                if ax_ok { "granted" } else { "not granted" },
                if sr_ok { "granted" } else { "not granted" }
            )
        } else {
            "Computer Use is currently available on macOS devices only.".into()
        };

        // ---- Browser Use card ----
        let mut browser_card = div()
            .flex()
            .flex_col()
            .p(CARD_PADDING)
            .mb_4()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_size(TEXT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .mb_2()
                    .child(t("Browser Use")),
            )
            .child(Self::row(
                "Enable Browser Use",
                Some(browser_hint),
                Switch::new("browser-use-enabled")
                    .checked(policy.browser_use_enabled)
                    .disabled(busy)
                    .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                        this.patch_automation(json!({ "browser_use_enabled": *enabled }), None, cx);
                    }))
                    .into_any_element(),
                cx,
            ))
            .child(Self::row(
                "Auto-allow website origins",
                Some(t("Skip per-site confirmation popups when agents use your Chrome browser.").into()),
                Switch::new("browser-auto-allow")
                    .checked(policy.browser_auto_allow_sites)
                    .disabled(busy)
                    .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                        this.patch_automation(json!({ "browser_auto_allow_sites": *enabled }), None, cx);
                    }))
                    .into_any_element(),
                cx,
            ))
            .child(Self::row(
                "Chrome Extension Native Host",
                Some(t("Register ai.codeany.browser with Chrome, Edge, Brave, and Arc on this device.").into()),
                Button::new("install-browser-host")
                    .outline()
                    .small()
                    .disabled(busy)
                    .app_label(t("Register Native Host"))
                    .on_click(cx.listener(|this, _, _, cx| this.install_browser_host(cx)))
                    .into_any_element(),
                cx,
            ));

        if !policy.allowed_sites.is_empty() {
            let mut sites_list = div().flex().flex_col().gap_2().pt_3().child(
                div()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Always-allowed websites")),
            );
            for (ix, origin) in policy.allowed_sites.iter().enumerate() {
                let origin_owned = origin.clone();
                sites_list = sites_list.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .py_1()
                        .px_2()
                        .rounded(theme.radius)
                        .bg(theme.secondary.opacity(0.4))
                        .child(div().text_size(TEXT).child(origin.clone()))
                        .child(
                            Button::new(("revoke-site", ix))
                                .ghost()
                                .small()
                                .disabled(busy)
                                .app_label(t("Revoke"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.patch_automation(
                                        json!({ "revoke_site": origin_owned }),
                                        Some(format!("Revoked {origin_owned}")),
                                        cx,
                                    );
                                })),
                        ),
                );
            }
            browser_card = browser_card.child(sites_list);
        }

        // ---- Computer Use card ----
        let mut computer_card = div()
            .flex()
            .flex_col()
            .p(CARD_PADDING)
            .mb_4()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_size(TEXT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .mb_2()
                    .child(t("Computer Use (macOS)")),
            )
            .child(Self::row(
                "Enable Computer Use",
                Some(comp_hint),
                Switch::new("computer-use-enabled")
                    .checked(policy.computer_use_enabled)
                    .disabled(busy || !comp_supported)
                    .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                        this.patch_automation(json!({ "computer_use_enabled": *enabled }), None, cx);
                    }))
                    .into_any_element(),
                cx,
            ))
            .child(Self::row(
                "Auto-allow desktop apps",
                Some(t("Skip per-app approval prompts (terminals, password managers, and System Settings stay blocked).").into()),
                Switch::new("computer-auto-allow")
                    .checked(policy.computer_auto_allow_apps)
                    .disabled(busy || !comp_supported)
                    .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                        this.patch_automation(json!({ "computer_auto_allow_apps": *enabled }), None, cx);
                    }))
                    .into_any_element(),
                cx,
            ))
            .when(comp_supported, |card| {
                card.child(Self::row(
                    "macOS Permissions",
                    Some(t("Prompt macOS Accessibility and Screen Recording permissions for CodeAny.").into()),
                    Button::new("request-computer-perms")
                        .outline()
                        .small()
                        .disabled(busy)
                        .app_label(t("Grant Permissions"))
                        .on_click(cx.listener(|this, _, _, cx| this.request_computer_permissions(cx)))
                        .into_any_element(),
                    cx,
                ))
            });

        if !policy.allowed_apps.is_empty() {
            let mut apps_list = div().flex().flex_col().gap_2().pt_3().child(
                div()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Always-allowed apps")),
            );
            for (ix, bundle) in policy.allowed_apps.iter().enumerate() {
                let bundle_owned = bundle.clone();
                apps_list = apps_list.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .py_1()
                        .px_2()
                        .rounded(theme.radius)
                        .bg(theme.secondary.opacity(0.4))
                        .child(div().text_size(TEXT).child(bundle.clone()))
                        .child(
                            Button::new(("revoke-app", ix))
                                .ghost()
                                .small()
                                .disabled(busy)
                                .app_label(t("Revoke"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.patch_automation(
                                        json!({ "revoke_app": bundle_owned }),
                                        Some(format!("Revoked {bundle_owned}")),
                                        cx,
                                    );
                                })),
                        ),
                );
            }
            computer_card = computer_card.child(apps_list);
        }

        // ---- Skills & MCP card ----
        let skills_dir = codeany_core::paths::skills_dir()
            .join(codeany_skills::SKILL_NAME)
            .display()
            .to_string();
        let skills_card = div()
            .flex()
            .flex_col()
            .p(CARD_PADDING)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_size(TEXT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .mb_2()
                    .child(t("Built-in CodeAny Skills & MCP")),
            )
            .when(!is_remote, |card| {
                card.child(Self::row(
                    "Bundled Skills",
                    Some(format!(
                        "Auto-synced to {skills_dir}. Link to ~/.agents/skills/codeany for external agents."
                    )),
                    Button::new("link-codeany-skills")
                        .outline()
                        .small()
                        .disabled(busy)
                        .app_label(t("Link Skills"))
                        .on_click(cx.listener(|this, _, _, cx| this.link_builtin_skills(cx)))
                        .into_any_element(),
                    cx,
                ))
            })
            .when(is_remote, |card| {
                card.child(
                    div()
                        .py_2()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(t("Built-in skills are automatically synced into `~/.codeany/skills/codeany/` on this device when CodeAny starts.")),
                )
            })
            .child(
                div()
                    .pt_2()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Run `codeany mcp` to expose all CodeAny CLI, FS, Browser, and Computer Use tools over MCP.")),
            );

        div()
            .flex()
            .flex_col()
            .child(self.device_heading("Browser & Computer", DeviceFilter::Automation, cx))
            .child(toolbar)
            .when_some(self.automation.note.clone(), |d, note| {
                d.child(
                    div()
                        .mb_3()
                        .px_3()
                        .py_2()
                        .rounded(theme.radius)
                        .bg(theme.secondary.opacity(0.6))
                        .text_size(TEXT)
                        .child(note),
                )
            })
            .when_some(self.automation.error.clone(), |d, err| {
                d.child(
                    div()
                        .mb_3()
                        .px_3()
                        .py_2()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.danger)
                        .text_size(TEXT)
                        .text_color(theme.danger)
                        .child(err),
                )
            })
            .child(browser_card)
            .child(computer_card)
            .child(skills_card)
            .into_any_element()
    }
}
