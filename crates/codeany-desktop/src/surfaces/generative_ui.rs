//! Generative UI surface: sandboxed WebView beside a conversation that renders
//! interactive charts, maps, and custom HTML/CSS/JS widgets with a live
//! `window.codeany.{submit, copy, openUrl}` IPC bridge back to the thread.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash as _, Hasher as _},
    path::PathBuf,
    time::Duration,
};

use codeany_core::ui_cards::{UiCard, build_generative_ui_html};
use futures::{StreamExt as _, channel::mpsc};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use gpui_webview::WebView;
use serde::Deserialize;

use super::{Extension, Host, Manifest, Request, Surface, SurfaceContext, SurfaceView};
use crate::{
    i18n::{t, tf},
    style::{AppButtonStyle as _, layout, size::TEXT},
};

#[derive(Default)]
pub struct GenerativeUiExt;

impl Extension for GenerativeUiExt {
    fn manifest(&self) -> &Manifest {
        static MANIFEST: Manifest = Manifest {
            id: "generative_ui",
            name: "Interactive GUI",
            icon: IconName::LayoutGrid,
            key: 'G',
        };
        &MANIFEST
    }

    fn multiple(&self) -> bool {
        true
    }

    fn listed(&self) -> bool {
        false
    }

    fn build(
        &self,
        _ctx: &SurfaceContext,
        host: Host,
        window: &mut Window,
        cx: &mut App,
    ) -> Box<dyn Surface> {
        let placeholder = UiCard::Widget(codeany_core::ui_cards::WidgetCardData {
            title: t("Interactive GUI").to_string(),
            subtitle: String::new(),
            description: String::new(),
            html: "<p>Ready.</p>".to_string(),
            height: None,
        });
        Box::new(cx.new(|cx| {
            GenerativeUiSurface::new(0, t("Interactive GUI").to_string(), placeholder, host, window, cx)
        }))
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BridgeMessage {
    Submit { payload: String },
    Copy { text: String },
    OpenUrl { url: String },
}

pub(crate) struct GenerativeUiSurface {
    thread_id: u64,
    title: String,
    card: UiCard,
    host: Host,
    active: bool,
    occluded: bool,
    dark_rendered: bool,
    html_source: String,
    html_file: Option<PathBuf>,
    webview: Option<Entity<WebView>>,
    webview_error: Option<String>,
    status_note: Option<String>,
    copied: bool,
    _ipc_task: Option<Task<()>>,
}

impl GenerativeUiSurface {
    pub(crate) fn new(
        thread_id: u64,
        title: String,
        card: UiCard,
        host: Host,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let dark = cx.theme().is_dark();
        let mut this = Self {
            thread_id,
            title,
            card,
            host,
            active: true,
            occluded: false,
            dark_rendered: dark,
            html_source: String::new(),
            html_file: None,
            webview: None,
            webview_error: None,
            status_note: None,
            copied: false,
            _ipc_task: None,
        };
        this.rebuild_and_load(true, window, cx);
        this
    }

    fn write_html_file(&mut self, dark: bool) -> Option<String> {
        let html = build_generative_ui_html(&self.card, dark)?;
        self.html_source = html.clone();
        let dir = codeany_core::paths::home().join("ui-cache");
        std::fs::create_dir_all(&dir).ok()?;
        let mut h = DefaultHasher::new();
        html.hash(&mut h);
        let path = dir.join(format!("gui-{:016x}.html", h.finish()));
        std::fs::write(&path, html.as_bytes()).ok()?;
        self.html_file = Some(path.clone());
        url::Url::from_file_path(path).ok().map(String::from)
    }

    fn rebuild_and_load(&mut self, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        let dark = cx.theme().is_dark();
        if !force && self.webview.is_some() && self.dark_rendered == dark {
            return;
        }
        self.dark_rendered = dark;
        let Some(url) = self.write_html_file(dark) else {
            self.webview_error = Some("Failed to build Generative UI HTML".to_string());
            return;
        };

        if let Some(webview) = &self.webview {
            webview.update(cx, |w, _| w.load_url(&url));
            self.webview_error = None;
            return;
        }

        let (tx, mut rx) = mpsc::unbounded::<String>();
        let builder = wry::WebViewBuilder::new()
            .with_url(&url)
            .with_ipc_handler(move |req| {
                let _ = tx.unbounded_send(req.body().clone());
            });

        match WebView::build(builder, window, cx) {
            Ok(webview) => {
                let entity = cx.new(|_| webview);
                if !self.active || self.occluded || window.has_active_dialog(cx) {
                    entity.update(cx, |w, _| w.hide());
                }
                self.webview = Some(entity);
                self.webview_error = None;
                self._ipc_task = Some(cx.spawn_in(window, async move |this, cx| {
                    while let Some(raw) = rx.next().await {
                        let Ok(msg) = serde_json::from_str::<BridgeMessage>(&raw) else {
                            continue;
                        };
                        let alive = this.update_in(cx, |this, window, cx| {
                            this.handle_bridge_message(msg, window, cx);
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                }));
            }
            Err(err) => {
                self.webview_error = Some(tf(
                    "Could not create a web view: {err}",
                    &[("err", err.to_string())],
                ));
            }
        }
    }

    fn handle_bridge_message(
        &mut self,
        msg: BridgeMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match msg {
            BridgeMessage::Submit { payload } => {
                let text = payload.trim().to_string();
                if text.is_empty() || self.thread_id == 0 {
                    return;
                }
                let host = self.host.clone();
                let thread_id = self.thread_id;
                window.defer(cx, move |window, cx| {
                    host.request(Request::SubmitToThread { thread_id, text }, window, cx);
                });
                self.status_note = Some(t("Sent to conversation").to_string());
                cx.notify();
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    this.update(cx, |this, cx| {
                        this.status_note = None;
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            BridgeMessage::Copy { text } => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.status_note = Some(t("Copied").to_string());
                cx.notify();
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_millis(1400)).await;
                    this.update(cx, |this, cx| {
                        this.status_note = None;
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            BridgeMessage::OpenUrl { url } => {
                let trimmed = url.trim();
                if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
                    cx.open_url(trimmed);
                }
            }
        }
    }

    fn update_webview_visibility(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(webview) = &self.webview {
            let show = self.active && !self.occluded && !window.has_active_dialog(cx);
            webview.update(cx, |w, _| {
                if show != w.visible() {
                    if show { w.show() } else { w.hide() }
                }
            });
        }
    }
}

impl SurfaceView for GenerativeUiSurface {
    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        self.update_webview_visibility(window, cx);
        cx.notify();
    }

    fn set_occluded(&mut self, occluded: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.occluded = occluded;
        self.update_webview_visibility(window, cx);
    }
}

impl Render for GenerativeUiSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.dark_rendered != cx.theme().is_dark() {
            self.rebuild_and_load(true, window, cx);
        }
        self.update_webview_visibility(window, cx);
        let theme = cx.theme().clone();
        let html_for_copy = self.html_source.clone();

        let toolbar = div()
            .w_full()
            .h(layout::HEADER)
            .px(layout::SPACE_3)
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.background)
            .flex()
            .items_center()
            .justify_between()
            .gap(layout::SPACE_2)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .child(
                        Icon::new(IconName::LayoutGrid)
                            .size(px(14.))
                            .text_color(theme.primary),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(TEXT)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(self.title.clone()),
                    )
                    .when_some(self.status_note.clone(), |row, note| {
                        row.child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded_md()
                                .bg(theme.success.opacity(0.14))
                                .text_size(rems(0.8))
                                .text_color(theme.success)
                                .child(note),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_1)
                    .child(
                        Button::new("genui-copy-html")
                            .small()
                            .ghost()
                            .app_icon(if self.copied { IconName::Check } else { IconName::Copy })
                            .app_label(if self.copied { t("Copied") } else { t("Copy HTML") })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(html_for_copy.clone()));
                                this.copied = true;
                                cx.notify();
                                cx.spawn(async move |this, cx| {
                                    cx.background_executor().timer(Duration::from_millis(1400)).await;
                                    this.update(cx, |this, cx| {
                                        this.copied = false;
                                        cx.notify();
                                    })
                                    .ok();
                                })
                                .detach();
                            })),
                    )
                    .child(
                        Button::new("genui-reload")
                            .small()
                            .ghost()
                            .app_icon(IconName::RefreshCw)
                            .tooltip(t("Reload"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.rebuild_and_load(true, window, cx);
                                cx.notify();
                            })),
                    ),
            );

        let content: AnyElement = if let Some(ref err) = self.webview_error {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p(layout::SPACE_6)
                .text_size(TEXT)
                .text_color(theme.danger)
                .child(err.clone())
                .into_any_element()
        } else if let Some(ref webview) = self.webview {
            div().size_full().child(webview.clone()).into_any_element()
        } else {
            div().size_full().into_any_element()
        };

        div()
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            .bg(theme.background)
            .child(toolbar)
            .child(div().flex_1().min_h_0().w_full().child(content))
    }
}
