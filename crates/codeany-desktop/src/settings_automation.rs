//! Settings → Multi-device sync → Browser & Computer:
//! Device-scoped controls for Browser Use (CodeAny Chrome Extension with guided
//! installation + independent Headless Chromium fallback + per-site allowlist),
//! macOS Computer Use (Accessibility / Screen Recording permissions + per-app
//! allowlist), and built-in CodeAny Skills / MCP linking.

use super::*;
use codeany_core::automation::Policy;
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum AutomationTab {
    #[default]
    Browser,
    Computer,
}

impl AutomationTab {
    const ALL: [AutomationTab; 2] = [AutomationTab::Browser, AutomationTab::Computer];

    fn label(self) -> &'static str {
        match self {
            AutomationTab::Browser => "Browser Use",
            AutomationTab::Computer => "Computer Use",
        }
    }
}

#[derive(Default)]
pub(super) struct AutomationState {
    pub(super) tab: AutomationTab,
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
        let tab = self.tab;
        *self = Self { tab, ..Default::default() };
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
                        } else if this.automation.error.is_none()
                            && let Err(err) = computer_res
                        {
                            this.automation.error = Some(format!("{err:#}"));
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

    fn check_computer_permissions(&mut self, request: bool, cx: &mut Context<Self>) {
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
                        json!({ "request": request }),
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
                        let ax = val["accessibility"].as_bool().unwrap_or(false);
                        let sr = val["screen_recording"].as_bool().unwrap_or(false);
                        this.automation.computer_perms = Some(val);
                        this.automation.note = Some(if ax && sr {
                            t("All required macOS permissions are granted.").to_string()
                        } else if request {
                            t("Opened macOS permission check. Grant the missing permission(s) in System Settings, then click Check Permissions.").to_string()
                        } else {
                            t("Permission status refreshed.").to_string()
                        });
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

    fn render_automation_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        div()
            .flex()
            .items_end()
            .gap_5()
            .border_b_1()
            .border_color(theme.border)
            .children(AutomationTab::ALL.into_iter().map(|tab| {
                let selected = self.automation.tab == tab;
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
                        this.automation.tab = tab;
                        cx.notify();
                    }))
            }))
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
        let active_tab = self.automation.tab;

        let refresh_btn = Button::new("refresh-automation")
            .outline()
            .small()
            .disabled(self.automation.loading || busy)
            .app_label(t("Refresh"))
            .on_click(cx.listener(|this, _, _, cx| this.load_automation(cx)));

        if self.automation.loading && !self.automation.loaded {
            return div()
                .flex()
                .flex_col()
                .child(self.device_heading("Automation", DeviceFilter::Automation, cx))
                .child(self.render_automation_tabs(cx))
                .child(Self::tab_toolbar(t("Loading…").into(), Some(refresh_btn), cx))
                .into_any_element();
        }

        let tab_desc = match active_tab {
            AutomationTab::Browser => t("Configure browser automation on the selected device."),
            AutomationTab::Computer => t("Configure desktop app control on the selected device."),
        };
        let toolbar = Self::tab_toolbar(tab_desc.into(), Some(refresh_btn), cx);

        let ext_connected = browser
            .as_ref()
            .is_some_and(|b| b["extension_connected"].as_bool().unwrap_or(false));
        let ext_hint = if ext_connected {
            let b = browser.as_ref().and_then(|v| v["extension"]["browser"].as_str()).unwrap_or("chrome");
            let ver = browser
                .as_ref()
                .and_then(|v| v["extension"]["extension_version"].as_str())
                .unwrap_or("");
            format!("{} ({b} {ver})", t("Extension connected"))
        } else {
            t("Install the CodeAny Browser Extension first to enable.").into()
        };

        let headless_ok = browser
            .as_ref()
            .is_some_and(|b| b["headless_available"].as_bool().unwrap_or(false));
        let headless_hint = format!(
            "{} ({})",
            t("Run a background headless Chromium without the browser extension."),
            if headless_ok { t("Chromium ready") } else { t("Chromium not detected") }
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
        let app_label = computer
            .as_ref()
            .and_then(|c| c["app_name"].as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(if cfg!(debug_assertions) { "CodeAny Dev" } else { "CodeAny" })
            .to_string();
        let comp_hint = if comp_supported {
            if ax_ok && sr_ok {
                t("Ready — Accessibility and Screen Recording permissions are granted.").to_string()
            } else {
                tf(
                    "Enable “{app}” in macOS Accessibility and Screen Recording below.",
                    &[("app", app_label.clone())],
                )
            }
        } else if is_remote && computer.is_none() && self.automation.error.is_some() {
            t("Could not check Computer Use permissions on this device.").to_string()
        } else {
            t("Computer Use is currently available on macOS devices only.").to_string()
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
                    .flex()
                    .items_center()
                    .justify_between()
                    .mb_2()
                    .child(
                        div()
                            .text_size(TEXT)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t("Browser Use")),
                    )
                    .child(
                        div()
                            .px_2()
                            .py(px(2.))
                            .rounded(theme.radius)
                            .text_xs()
                            .bg(if ext_connected {
                                theme.primary.opacity(0.14)
                            } else {
                                theme.secondary.opacity(0.7)
                            })
                            .text_color(if ext_connected {
                                theme.primary
                            } else {
                                theme.muted_foreground
                            })
                            .child(if ext_connected {
                                t("Extension connected")
                            } else {
                                t("Extension not installed")
                            }),
                    ),
            )
            .child(Self::row(
                "Operate your browser (Chrome Extension)",
                Some(ext_hint),
                Switch::new("browser-use-enabled")
                    .checked(ext_connected && policy.browser_use_enabled)
                    .disabled(busy || !ext_connected)
                    .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                        this.patch_automation(json!({ "browser_use_enabled": *enabled }), None, cx);
                    }))
                    .into_any_element(),
                cx,
            ));

        if ext_connected {
            browser_card = browser_card.child(Self::row(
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
            ));
        }

        // Independent Headless Chromium fallback toggle (especially useful on remote Linux servers).
        browser_card = browser_card.child(Self::row(
            "Headless Browser (Chromium)",
            Some(headless_hint),
            Switch::new("headless-browser-enabled")
                .checked(policy.headless_browser_enabled)
                .disabled(busy || !headless_ok)
                .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                    this.patch_automation(json!({ "headless_browser_enabled": *enabled }), None, cx);
                }))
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
        let perms_ready = ax_ok && sr_ok;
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
                    .flex()
                    .items_center()
                    .justify_between()
                    .mb_2()
                    .child(
                        div()
                            .text_size(TEXT)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t("Computer Use (macOS)")),
                    )
                    .when(comp_supported, |row| {
                        row.child(
                            div()
                                .px_2()
                                .py(px(2.))
                                .rounded(theme.radius)
                                .text_xs()
                                .bg(if perms_ready {
                                    theme.primary.opacity(0.14)
                                } else {
                                    theme.secondary.opacity(0.7)
                                })
                                .text_color(if perms_ready {
                                    theme.primary
                                } else {
                                    theme.muted_foreground
                                })
                                .child(if perms_ready {
                                    t("Permissions ready")
                                } else {
                                    t("Permissions required")
                                }),
                        )
                    }),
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
                let perm_row = |id_prefix: &'static str,
                                label: &'static str,
                                desc: &'static str,
                                granted: bool,
                                settings_url: &'static str,
                                cx: &mut Context<Self>| {
                    let status_badge: AnyElement = if granted {
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .py(px(2.))
                            .rounded(theme.radius)
                            .bg(theme.primary.opacity(0.14))
                            .text_xs()
                            .text_color(theme.primary)
                            .child(Icon::new(IconName::Check).size(px(12.)).text_color(theme.primary))
                            .child(t("Granted"))
                            .into_any_element()
                    } else {
                        let mut controls = div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .px_2()
                                    .py(px(2.))
                                    .rounded(theme.radius)
                                    .bg(theme.secondary.opacity(0.75))
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(t("Not granted")),
                            );
                        if !is_remote {
                            let should_request = id_prefix == "open-macos-ax" || ax_ok;
                            controls = controls.child(
                                Button::new(id_prefix)
                                    .outline()
                                    .small()
                                    .disabled(busy)
                                    .app_label(t("Open System Settings"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if should_request {
                                            this.check_computer_permissions(true, cx);
                                        }
                                        cx.open_url(settings_url);
                                    })),
                            );
                        }
                        controls.into_any_element()
                    };

                    div()
                        .py_2()
                        .px_3()
                        .rounded(theme.radius)
                        .bg(theme.secondary.opacity(0.35))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(div().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(t(label)))
                                .child(div().text_xs().text_color(theme.muted_foreground).child(t(desc))),
                        )
                        .child(status_badge)
                };

                card.child(
                    div()
                        .pt_3()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(TEXT)
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(tf("macOS Permissions ({app})", &[("app", app_label.clone())])),
                                )
                                .child(
                                    Button::new("check-computer-perms")
                                        .outline()
                                        .small()
                                        .disabled(busy)
                                        .app_label(t("Check Permissions"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.check_computer_permissions(false, cx);
                                        })),
                                ),
                        )
                        .child(perm_row(
                            "open-macos-ax",
                            "Accessibility",
                            "Required to inspect UI elements and click or type in desktop apps.",
                            ax_ok,
                            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
                            cx,
                        ))
                        .child(perm_row(
                            "open-macos-sr",
                            "Screen Recording",
                            "Required to capture window screenshots for visual understanding.",
                            sr_ok,
                            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
                            cx,
                        )),
                )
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

        let tab_body = match active_tab {
            AutomationTab::Browser => browser_card,
            AutomationTab::Computer => computer_card,
        };

        div()
            .flex()
            .flex_col()
            .child(self.device_heading("Automation", DeviceFilter::Automation, cx))
            .child(self.render_automation_tabs(cx))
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
            .child(tab_body)
            .into_any_element()
    }
}
