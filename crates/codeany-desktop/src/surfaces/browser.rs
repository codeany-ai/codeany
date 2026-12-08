//! Browser: a real web page beside a conversation.
//!
//! - On this device (`ctx.machine == None`): a native WKWebView through `wry`.
//! - On a remote device (`ctx.machine == Some(device)`, including paired Macs/PCs
//!   and headless Linux VPS servers):
//!   - Loopback URLs (`localhost`, `127.0.0.1`, etc.) automatically render in a
//!     native local WKWebView over a multiplexed TCP port-forwarding tunnel for
//!     100% native Retina clarity, with automatic fallback and a toolbar toggle
//!     to the remote Chromium stream.
//!   - All other URLs stream a HiDPI Chromium CDP screencast (with idle lossless
//!     PNG settle frames) from that remote machine's [`crate::browser_host`].

use crate::style::AppButtonStyle as _;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{SinkExt as _, StreamExt as _, channel::mpsc};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use gpui_webview::WebView;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::{Extension, Host, Manifest, Surface, SurfaceContext, SurfaceView, empty_state};
use crate::i18n::{t, tf};
use crate::style::size::{ICON, TEXT};

const MOUSE_MOVE_THROTTLE: Duration = Duration::from_millis(33);

pub struct Browser {
    manifest: Manifest,
}

impl Default for Browser {
    fn default() -> Self {
        Self {
            manifest: Manifest {
                id: "browser",
                name: "Browser",
                icon: IconName::Globe,
                key: 'B',
            },
        }
    }
}

impl Extension for Browser {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn build(&self, ctx: &SurfaceContext, _host: Host, window: &mut Window, cx: &mut App) -> Box<dyn Surface> {
        let machine = ctx.machine.clone();
        Box::new(cx.new(|cx| BrowserSurface::new(machine, window, cx)))
    }
}

/// Rewrite unspecified bind addresses (`0.0.0.0`, `[::]`) to connectable local
/// loopback hosts so local WKWebView / WebView2 can load dev servers printed as
/// e.g. `http://0.0.0.0:8000` or `http://[::]:3000`.
fn normalize_local_webview_url(raw: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(raw.trim()) else {
        return raw.to_string();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return raw.to_string();
    }
    match parsed.host() {
        Some(url::Host::Ipv4(ip)) if ip.is_unspecified() => {
            let _ = parsed.set_host(Some("127.0.0.1"));
            parsed.into()
        }
        Some(url::Host::Ipv6(ip)) if ip.is_unspecified() => {
            let _ = parsed.set_host(Some("localhost"));
            parsed.into()
        }
        _ => raw.to_string(),
    }
}

/// Make what was typed into a URL: add a scheme, or search for it.
fn to_url(input: &str) -> String {
    let input = input.trim();
    if input.contains("://") || input.starts_with("about:") {
        return input.to_string();
    }
    let host = input.split(['/', ':']).next().unwrap_or("");
    if host == "localhost" || host.parse::<std::net::Ipv4Addr>().is_ok() {
        return format!("http://{input}");
    }
    if input.contains('.') && !input.contains(' ') {
        return format!("https://{input}");
    }
    let query: String = input
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            b' ' => "+".into(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("https://www.google.com/search?q={query}")
}

const PNG_MAGIC: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn decode_frame_to_bgra(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let format = if bytes.starts_with(PNG_MAGIC) {
        image::ImageFormat::Png
    } else {
        image::ImageFormat::Jpeg
    };
    let mut rgba = image::load_from_memory_with_format(bytes, format)
        .ok()?
        .into_rgba8();
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(rgba)])))
}

fn dpr_key(dpr: f64) -> u32 {
    (dpr * 100.0).round() as u32
}

#[derive(Clone, Debug)]
struct TunnelRoute {
    remote_port: u16,
    local_port: u16,
    remote_host: String,
}

enum RemoteEvent {
    Frame(Arc<RenderImage>),
    Ready {
        url: String,
        ports: Vec<u16>,
    },
    Navigated {
        url: String,
        can_back: bool,
        can_forward: bool,
    },
    Ports(Vec<u16>),
    Error(String),
    Closed,
}

struct RemoteSession {
    tx: mpsc::UnboundedSender<String>,
    _pump: Task<()>,
}

pub struct BrowserSurface {
    machine: Option<String>,
    address: Entity<InputState>,
    /// The address bar's placeholder as last set, to follow language changes.
    placeholder: &'static str,
    // Local WKWebView state (also used for native-tunneled remote localhost pages)
    webview: Option<Entity<WebView>>,
    _url_updates: Option<Task<()>>,
    tunnel_route: Option<TunnelRoute>,
    tunnel_connecting: bool,
    tunnel_generation: u64,
    prefer_remote_stream: bool,
    // Remote Chromium CDP screencast state
    remote: Option<RemoteSession>,
    remote_connecting: bool,
    remote_frame: Option<Arc<RenderImage>>,
    remote_can_back: bool,
    remote_can_forward: bool,
    remote_has_page: bool,
    viewport_bounds: Bounds<Pixels>,
    viewport_sent: (u32, u32, u32),
    viewport_focus: FocusHandle,
    last_mouse_move: Instant,
    // Shared state
    current_url: String,
    error: Option<String>,
    opening_local: bool,
    open_local_error: Option<SharedString>,
    _open_local_error_task: Option<Task<()>>,
    active: bool,
    occluded: bool,
    dev_ports: Vec<u16>,
    _subscriptions: Vec<Subscription>,
}

impl BrowserSurface {
    fn new(machine: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = t("Search or enter a URL");
        let address = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscriptions = vec![cx.subscribe_in(&address, window, |this, address, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                let text = address.read(cx).value().to_string();
                if !text.trim().is_empty() {
                    this.load(&to_url(&text), window, cx);
                }
            }
        })];
        let mut this = Self {
            machine: machine.clone(),
            address,
            placeholder,
            webview: None,
            _url_updates: None,
            tunnel_route: None,
            tunnel_connecting: false,
            tunnel_generation: 0,
            prefer_remote_stream: false,
            remote: None,
            remote_connecting: false,
            remote_frame: None,
            remote_can_back: false,
            remote_can_forward: false,
            remote_has_page: false,
            viewport_bounds: Bounds::default(),
            viewport_sent: (960, 720, 100),
            viewport_focus: cx.focus_handle(),
            last_mouse_move: Instant::now() - MOUSE_MOVE_THROTTLE,
            current_url: String::new(),
            error: None,
            opening_local: false,
            open_local_error: None,
            _open_local_error_task: None,
            active: true,
            occluded: false,
            dev_ports: Vec::new(),
            _subscriptions: subscriptions,
        };
        if machine.is_none() {
            this.load_local_dev_ports(cx);
        } else {
            this.connect_remote(None, window, cx);
        }
        this.address.update(cx, |address, cx| address.focus(window, cx));
        this
    }

    fn load_local_dev_ports(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let ports = cx
                .background_executor()
                .spawn(async { crate::browser_host::listening_dev_ports() })
                .await;
            this.update(cx, |this, cx| {
                if this.machine.is_none() {
                    this.dev_ports = ports;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn reset_remote(&mut self, cx: &mut Context<Self>) {
        self.remote = None;
        self.remote_connecting = false;
        self.remote_can_back = false;
        self.remote_can_forward = false;
        self.remote_has_page = false;
        if let Some(old) = self.remote_frame.take() {
            cx.defer(move |cx| {
                if let Some(window) = cx.active_window() {
                    let _ = window.update(cx, |_, window, _| window.drop_image(old));
                }
            });
        }
    }

    fn send_remote(&self, payload: Value) {
        if let Some(remote) = &self.remote {
            let _ = remote.tx.unbounded_send(payload.to_string());
        }
    }

    fn desired_viewport(&self, window: &Window) -> (u32, u32, f64) {
        let w = (f32::from(self.viewport_bounds.size.width).round() as u32).clamp(320, 2400);
        let h = (f32::from(self.viewport_bounds.size.height).round() as u32).clamp(240, 1800);
        let dpr = f64::from(window.scale_factor()).clamp(1.0, 2.0);
        let w = if self.viewport_bounds.size.width > px(10.) { w } else { 960 };
        let h = if self.viewport_bounds.size.height > px(10.) { h } else { 720 };
        (w, h, dpr)
    }

    fn connect_remote(&mut self, initial_url: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(machine) = self.machine.clone() else {
            return;
        };
        self.reset_remote(cx);
        self.remote_connecting = true;
        self.error = None;
        if let Some(url) = &initial_url {
            self.current_url = url.clone();
            self.remote_has_page = true;
            self.address
                .update(cx, |address, cx| address.set_value(url.clone(), window, cx));
        }

        let (width, height, dpr) = self.desired_viewport(window);
        self.viewport_sent = (width, height, dpr_key(dpr));
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded::<String>();
        let (evt_tx, mut evt_rx) = mpsc::unbounded::<RemoteEvent>();

        let machine_for_task = machine.clone();
        let initial_for_task = initial_url.clone();
        crate::agl_bridge::runtime().spawn(async move {
            let ws = match crate::agl_bridge::open(Some(&machine_for_task), crate::browser_host::SERVICE).await {
                Ok(ws) => ws,
                Err(err) => {
                    let _ = evt_tx.unbounded_send(RemoteEvent::Error(format!("{err:#}")));
                    return;
                }
            };
            let (mut ws_tx, mut ws_rx) = ws.split();
            let open_msg = json!({
                "op": "open",
                "width": width,
                "height": height,
                "dpr": dpr,
                "supports_png": true,
                "url": initial_for_task,
            })
            .to_string();
            if ws_tx.send(Message::Text(open_msg.into())).await.is_err() {
                let _ = evt_tx.unbounded_send(RemoteEvent::Closed);
                return;
            }

            let writer = async move {
                while let Some(cmd) = cmd_rx.next().await {
                    if ws_tx.send(Message::Text(cmd.into())).await.is_err() {
                        break;
                    }
                }
            };
            let reader = async move {
                while let Some(msg) = ws_rx.next().await {
                    match msg {
                        Ok(Message::Binary(bytes)) => {
                            let evt_tx = evt_tx.clone();
                            let decoded = tokio::task::spawn_blocking(move || decode_frame_to_bgra(&bytes)).await;
                            if let Ok(Some(frame)) = decoded {
                                if evt_tx.unbounded_send(RemoteEvent::Frame(frame)).is_err() {
                                    break;
                                }
                            }
                        }
                        Ok(Message::Text(text)) => {
                            let Ok(val) = serde_json::from_str::<Value>(&text) else {
                                continue;
                            };
                            match val["event"].as_str().unwrap_or("") {
                                "ready" => {
                                    let url = val["url"].as_str().unwrap_or("").to_string();
                                    let ports = val["ports"]
                                        .as_array()
                                        .map(|arr| {
                                            arr.iter()
                                                .filter_map(|v| v.as_u64().and_then(|p| u16::try_from(p).ok()))
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let _ = evt_tx.unbounded_send(RemoteEvent::Ready { url, ports });
                                }
                                "navigated" => {
                                    let url = val["url"].as_str().unwrap_or("").to_string();
                                    let can_back = val["can_back"].as_bool().unwrap_or(false);
                                    let can_forward = val["can_forward"].as_bool().unwrap_or(false);
                                    let _ = evt_tx.unbounded_send(RemoteEvent::Navigated {
                                        url,
                                        can_back,
                                        can_forward,
                                    });
                                }
                                "ports" => {
                                    let ports = val["ports"]
                                        .as_array()
                                        .map(|arr| {
                                            arr.iter()
                                                .filter_map(|v| v.as_u64().and_then(|p| u16::try_from(p).ok()))
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    let _ = evt_tx.unbounded_send(RemoteEvent::Ports(ports));
                                }
                                "error" => {
                                    let message = val["message"]
                                        .as_str()
                                        .unwrap_or("Remote browser error")
                                        .to_string();
                                    let _ = evt_tx.unbounded_send(RemoteEvent::Error(message));
                                }
                                _ => {}
                            }
                        }
                        Ok(Message::Close(_)) | Err(_) => break,
                        _ => {}
                    }
                }
                let _ = evt_tx.unbounded_send(RemoteEvent::Closed);
            };
            tokio::select! {
                _ = writer => {}
                _ = reader => {}
            }
        });

        let expected_machine = machine.clone();
        let pump = cx.spawn_in(window, async move |this, cx| {
            while let Some(evt) = evt_rx.next().await {
                let alive = this.update_in(cx, |this, window, cx| {
                    if this.machine.as_deref() != Some(expected_machine.as_str()) {
                        return;
                    }
                    match evt {
                        RemoteEvent::Frame(frame) => {
                            this.remote_connecting = false;
                            if let Some(old) = this.remote_frame.replace(frame) {
                                let _ = window.drop_image(old);
                            }
                            cx.notify();
                        }
                        RemoteEvent::Ready { url, ports } => {
                            this.remote_connecting = false;
                            this.dev_ports = ports;
                            if this.tunnel_route.is_none()
                                && !this.tunnel_connecting
                                && !url.is_empty()
                                && url != "about:blank"
                            {
                                this.current_url = url.clone();
                                this.remote_has_page = true;
                                this.address
                                    .update(cx, |address, cx| address.set_value(url, window, cx));
                            }
                            cx.notify();
                        }
                        RemoteEvent::Navigated {
                            url,
                            can_back,
                            can_forward,
                        } => {
                            this.remote_can_back = can_back;
                            this.remote_can_forward = can_forward;
                            if this.tunnel_route.is_none()
                                && !this.tunnel_connecting
                                && !url.is_empty()
                                && url != "about:blank"
                            {
                                this.current_url = url.clone();
                                this.remote_has_page = true;
                                this.address
                                    .update(cx, |address, cx| address.set_value(url, window, cx));
                            }
                            cx.notify();
                        }
                        RemoteEvent::Ports(ports) => {
                            this.dev_ports = ports;
                            cx.notify();
                        }
                        RemoteEvent::Error(err) => {
                            this.remote_connecting = false;
                            if this.tunnel_route.is_none() && !this.tunnel_connecting {
                                this.error = Some(err);
                            }
                            cx.notify();
                        }
                        RemoteEvent::Closed => {
                            this.remote_connecting = false;
                            this.remote = None;
                            cx.notify();
                        }
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        self.remote = Some(RemoteSession {
            tx: cmd_tx,
            _pump: pump,
        });
        cx.notify();
    }

    fn hide_webview(&self, cx: &mut Context<Self>) {
        if let Some(webview) = &self.webview {
            webview.update(cx, |webview, _| webview.hide());
        }
    }

    fn update_webview_visibility(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(webview) = &self.webview {
            let using_webview = self.machine.is_none() || self.tunnel_route.is_some();
            // The native view draws above everything; keep it out of dialogs and popovers.
            let covered = self.occluded || window.has_active_dialog(cx);
            let show = self.active && !covered && using_webview;
            webview.update(cx, |webview, _| {
                if show != webview.visible() {
                    if show { webview.show() } else { webview.hide() }
                }
            });
        }
    }

    fn open_in_webview(&mut self, local_url: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(webview) = &self.webview {
            webview.update(cx, |webview, _| {
                webview.load_url(local_url);
            });
            self.update_webview_visibility(window, cx);
            self.error = None;
            cx.notify();
            return;
        }
        // Keep the address bar in step with in-page navigation.
        let (tx, mut rx) = mpsc::unbounded::<String>();
        let builder = wry::WebViewBuilder::new()
            .with_url(local_url)
            .with_on_page_load_handler(move |_, url| {
                let _ = tx.unbounded_send(url);
            });
        match WebView::build(builder, window, cx) {
            Ok(webview) => {
                self.webview = Some(cx.new(|_| webview));
                self.update_webview_visibility(window, cx);
                self.error = None;
                self._url_updates = Some(cx.spawn_in(window, async move |this, cx| {
                    while let Some(url) = rx.next().await {
                        let alive = this.update_in(cx, |this, window, cx| {
                            if this.machine.is_some() && this.tunnel_route.is_none() {
                                return;
                            }
                            let display_url = if let Some(route) = &this.tunnel_route {
                                crate::browser_host::unrewrite_loopback_url(
                                    &url,
                                    route.local_port,
                                    route.remote_port,
                                    Some(&route.remote_host),
                                )
                            } else {
                                url
                            };
                            this.current_url = display_url.clone();
                            this.address
                                .update(cx, |address, cx| address.set_value(display_url, window, cx));
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                }));
            }
            Err(err) => self.error = Some(tf("Could not create a web view: {err}", &[("err", err.to_string())])),
        }
        cx.notify();
    }

    fn load_via_remote_stream(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.tunnel_generation = self.tunnel_generation.wrapping_add(1);
        self.tunnel_connecting = false;
        self.tunnel_route = None;
        self.hide_webview(cx);
        self.remote_has_page = true;
        self.error = None;
        if self.remote.is_some() {
            self.send_remote(json!({ "op": "navigate", "url": url }));
        } else {
            self.connect_remote(Some(url.to_string()), window, cx);
        }
        cx.notify();
    }

    fn load_via_tunnel(
        &mut self,
        url: &str,
        notify_on_error: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(machine) = self.machine.clone() else {
            return;
        };
        self.tunnel_generation = self.tunnel_generation.wrapping_add(1);
        let generation = self.tunnel_generation;
        self.tunnel_connecting = true;
        self.remote_has_page = true;
        self.error = None;
        cx.notify();

        let url_owned = url.to_string();
        let remote_host = crate::browser_host::loopback_host(url).unwrap_or_else(|| "localhost".to_string());
        let (tx, rx) = futures::channel::oneshot::channel();
        let machine_for_task = machine.clone();
        let url_for_task = url_owned.clone();
        crate::agl_bridge::runtime().spawn(async move {
            let res = crate::browser_host::resolve_local_browser_forward(&machine_for_task, &url_for_task).await;
            let _ = tx.send(res);
        });

        let expected_machine = machine;
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.machine.as_deref() != Some(expected_machine.as_str())
                    || this.tunnel_generation != generation
                {
                    return;
                }
                this.tunnel_connecting = false;
                match res {
                    Ok(Ok(Some(fwd))) => {
                        this.reset_remote(cx);
                        this.tunnel_route = Some(TunnelRoute {
                            remote_port: fwd.remote_port,
                            local_port: fwd.local_port,
                            remote_host,
                        });
                        this.open_in_webview(&fwd.local_url, window, cx);
                    }
                    Ok(Ok(None)) => {
                        this.load_via_remote_stream(&url_owned, window, cx);
                    }
                    Ok(Err(err)) => {
                        if notify_on_error {
                            this.prefer_remote_stream = true;
                            this.set_open_local_error(format!("{err:#}"), cx);
                        }
                        this.load_via_remote_stream(&url_owned, window, cx);
                    }
                    Err(_) => {
                        if notify_on_error {
                            this.prefer_remote_stream = true;
                            this.set_open_local_error(t("Could not forward remote port").to_string(), cx);
                        }
                        this.load_via_remote_stream(&url_owned, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn toggle_remote_render_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.machine.is_none() || !crate::browser_host::is_loopback_url(&self.current_url) {
            return;
        }
        let url = self.current_url.clone();
        if self.tunnel_route.is_some() || (!self.prefer_remote_stream && self.tunnel_connecting) {
            self.prefer_remote_stream = true;
            self.load_via_remote_stream(&url, window, cx);
        } else {
            self.prefer_remote_stream = false;
            self.load_via_tunnel(&url, true, window, cx);
        }
    }

    fn load(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.current_url = url.to_string();
        self.address
            .update(cx, |address, cx| address.set_value(url.to_string(), window, cx));
        if self.machine.is_some() {
            if !self.prefer_remote_stream && crate::browser_host::is_loopback_url(url) {
                self.load_via_tunnel(url, false, window, cx);
            } else {
                self.load_via_remote_stream(url, window, cx);
            }
            return;
        }
        let local_url = normalize_local_webview_url(url);
        self.open_in_webview(&local_url, window, cx);
    }

    fn navigate(&mut self, back: bool, cx: &mut Context<Self>) {
        if self.machine.is_some() && self.tunnel_route.is_none() {
            self.send_remote(json!({ "op": if back { "back" } else { "forward" } }));
            return;
        }
        if let Some(webview) = &self.webview {
            webview.update(cx, |webview, _| {
                let _ = if back { webview.back() } else { webview.forward() };
            });
        }
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tunnel_route.is_some() {
            if let Some(webview) = &self.webview {
                let _ = webview.read(cx).raw().reload();
            }
            return;
        }
        if self.machine.is_some() {
            if !self.prefer_remote_stream && crate::browser_host::is_loopback_url(&self.current_url) {
                let url = self.current_url.clone();
                self.load_via_tunnel(&url, false, window, cx);
                return;
            }
            if self.remote.is_some() {
                self.send_remote(json!({ "op": "reload" }));
            } else {
                let url = (!self.current_url.is_empty()).then(|| self.current_url.clone());
                self.connect_remote(url, window, cx);
            }
            return;
        }
        if let Some(webview) = &self.webview {
            let _ = webview.read(cx).raw().reload();
        }
    }

    fn set_open_local_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.open_local_error = Some(message.into());
        self._open_local_error_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(6)).await;
            let _ = this.update(cx, |this, cx| {
                this.open_local_error = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn open_in_local_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = self.current_url.trim().to_string();
        if url.is_empty() || self.opening_local {
            return;
        }
        let Some(machine) = self.machine.clone() else {
            cx.open_url(&url);
            return;
        };
        if !crate::browser_host::is_loopback_url(&url) {
            cx.open_url(&url);
            return;
        }
        self.opening_local = true;
        self.open_local_error = None;
        cx.notify();

        let (tx, rx) = futures::channel::oneshot::channel();
        let expected_machine = machine.clone();
        crate::agl_bridge::runtime().spawn(async move {
            let res = crate::browser_host::resolve_local_browser_url(&machine, &url).await;
            let _ = tx.send(res);
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                if this.machine.as_deref() != Some(expected_machine.as_str()) {
                    this.opening_local = false;
                    return;
                }
                this.opening_local = false;
                match res {
                    Ok(Ok(local_url)) => {
                        cx.open_url(&local_url);
                    }
                    Ok(Err(err)) => {
                        this.set_open_local_error(format!("{err:#}"), cx);
                    }
                    Err(_) => {
                        this.set_open_local_error(t("Could not forward remote port").to_string(), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn viewport_point(&self, pos: Point<Pixels>) -> (f64, f64) {
        let x = f32::from(pos.x - self.viewport_bounds.origin.x).max(0.0);
        let y = f32::from(pos.y - self.viewport_bounds.origin.y).max(0.0);
        (f64::from(x), f64::from(y))
    }

    fn handle_remote_mouse(
        &mut self,
        kind: &str,
        pos: Point<Pixels>,
        button: &str,
        clicks: usize,
        modifiers: Modifiers,
    ) {
        if kind == "move" {
            let now = Instant::now();
            if now.duration_since(self.last_mouse_move) < MOUSE_MOVE_THROTTLE {
                return;
            }
            self.last_mouse_move = now;
        }
        let (x, y) = self.viewport_point(pos);
        self.send_remote(json!({
            "op": "mouse",
            "kind": kind,
            "x": x,
            "y": y,
            "button": button,
            "clicks": clicks.max(1),
            "modifiers": cdp_modifiers(modifiers),
        }));
    }

    fn handle_remote_key(&mut self, down: bool, event: &Keystroke, cx: &mut Context<Self>) {
        // Handle Cmd/Ctrl+V paste directly from local clipboard into remote browser!
        if down
            && (event.modifiers.platform || event.modifiers.control)
            && !event.modifiers.alt
            && event.key.eq_ignore_ascii_case("v")
        {
            if let Some(item) = cx.read_from_clipboard()
                && let Some(text) = item.text()
                && !text.is_empty()
            {
                self.send_remote(json!({ "op": "text", "text": text }));
            }
            return;
        }

        let mods = cdp_modifiers(event.modifiers);
        let has_cmd = event.modifiers.platform || event.modifiers.control || event.modifiers.alt;

        // Printable text without command modifiers → Input.insertText (handles IME & symbols cleanly).
        if down
            && !has_cmd
            && let Some(ch) = event.key_char.as_deref()
            && !ch.is_empty()
            && !ch.chars().all(char::is_control)
        {
            self.send_remote(json!({ "op": "text", "text": ch }));
            return;
        }

        if let Some((cdp_key, cdp_code, vk, text)) = map_cdp_key(&event.key) {
            self.send_remote(json!({
                "op": "key",
                "kind": if down { "down" } else { "up" },
                "key": cdp_key,
                "code": cdp_code,
                "key_code": vk,
                "text": if down && !has_cmd { text } else { "" },
                "modifiers": mods,
            }));
        } else if event.key.len() == 1 {
            let ch = event.key.as_str();
            let vk = ch.bytes().next().unwrap_or(0).to_ascii_uppercase() as u64;
            self.send_remote(json!({
                "op": "key",
                "kind": if down { "down" } else { "up" },
                "key": ch,
                "code": format!("Key{}", ch.to_ascii_uppercase()),
                "key_code": vk,
                "text": "",
                "modifiers": mods,
            }));
        }
    }

    fn render_start(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if self.dev_ports.is_empty() {
            return empty_state(t("Enter a URL above, e.g. localhost:3000"), cx).into_any_element();
        }
        let heading = match &self.machine {
            Some(device) => tf("Running on {name}", &[("name", super::preview::device_display_name(device))]),
            None => t("Running on this Mac").to_string(),
        };
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .mb_1()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(heading),
            )
            .children(self.dev_ports.iter().map(|port| {
                let url = format!("http://localhost:{port}");
                div()
                    .id(("dev-port", *port as usize))
                    .h(px(32.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .text_size(TEXT)
                    .hover(|this| this.bg(theme.list_hover))
                    .child(Icon::new(IconName::Globe).size(ICON).text_color(theme.muted_foreground))
                    .child(format!("localhost:{port}"))
                    .on_click(cx.listener(move |this, _, window, cx| this.load(&url, window, cx)))
            }))
            .into_any_element()
    }

    fn render_remote_viewport(&self, cx: &mut Context<Self>) -> AnyElement {
        let entity = cx.entity().downgrade();
        let frame = self.remote_frame.clone();
        let connecting = self.remote_connecting;
        let error = self.error.clone();
        let has_page = self.remote_has_page;
        let theme = cx.theme().clone();

        if let Some(err) = error {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .px_6()
                .gap_3()
                .child(
                    div()
                        .max_w(px(420.))
                        .text_center()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(err),
                )
                .child(
                    Button::new("remote-browser-retry")
                        .outline()
                        .small()
                        .app_label(t("Retry"))
                        .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
                )
                .into_any_element();
        }

        if !has_page {
            if connecting && self.dev_ports.is_empty() {
                return empty_state(t("Connecting to remote browser…"), cx).into_any_element();
            }
            return self.render_start(cx);
        }

        let Some(frame) = frame else {
            return empty_state(t("Connecting to remote browser…"), cx).into_any_element();
        };

        div()
            .id("remote-browser-viewport")
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(theme.background)
            .track_focus(&self.viewport_focus)
            .cursor_default()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.viewport_focus.focus(window, cx);
                    this.handle_remote_mouse("down", event.position, "left", event.click_count, event.modifiers);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, _| {
                    this.handle_remote_mouse("up", event.position, "left", event.click_count, event.modifiers);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.viewport_focus.focus(window, cx);
                    this.handle_remote_mouse("down", event.position, "right", event.click_count, event.modifiers);
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, event: &MouseUpEvent, _, _| {
                    this.handle_remote_mouse("up", event.position, "right", event.click_count, event.modifiers);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, _| {
                this.handle_remote_mouse("move", event.position, "none", 0, event.modifiers);
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, _| {
                let (x, y) = this.viewport_point(event.position);
                let delta = event.delta.pixel_delta(px(20.));
                this.send_remote(json!({
                    "op": "wheel",
                    "x": x,
                    "y": y,
                    "dx": -f64::from(f32::from(delta.x)),
                    "dy": -f64::from(f32::from(delta.y)),
                    "modifiers": cdp_modifiers(event.modifiers),
                }));
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                cx.stop_propagation();
                this.handle_remote_key(true, &event.keystroke, cx);
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, _, cx| {
                cx.stop_propagation();
                this.handle_remote_key(false, &event.keystroke, cx);
            }))
            .child(img(frame).size_full().object_fit(ObjectFit::Fill))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .child(
                        canvas(
                            move |bounds, window, cx| {
                                let w = (f32::from(bounds.size.width).round() as u32).clamp(240, 2560);
                                let h = (f32::from(bounds.size.height).round() as u32).clamp(200, 2000);
                                let dpr = f64::from(window.scale_factor()).clamp(1.0, 2.0);
                                let target = (w, h, dpr_key(dpr));
                                let _ = entity.update(cx, |this, _| {
                                    this.viewport_bounds = bounds;
                                    if this.viewport_sent != target && w >= 240 && h >= 200 {
                                        this.viewport_sent = target;
                                        this.send_remote(json!({
                                            "op": "resize",
                                            "width": w,
                                            "height": h,
                                            "dpr": dpr,
                                        }));
                                    }
                                });
                            },
                            |_, _, _, _| {},
                        )
                        .size_full(),
                    ),
            )
            .into_any_element()
    }
}

fn cdp_modifiers(m: Modifiers) -> u64 {
    let mut bits = 0u64;
    if m.alt {
        bits |= 1;
    }
    if m.control {
        bits |= 2;
    }
    if m.platform {
        bits |= 4;
    }
    if m.shift {
        bits |= 8;
    }
    bits
}

fn map_cdp_key(key: &str) -> Option<(&'static str, &'static str, u64, &'static str)> {
    match key {
        "enter" => Some(("Enter", "Enter", 13, "\r")),
        "backspace" => Some(("Backspace", "Backspace", 8, "")),
        "delete" => Some(("Delete", "Delete", 46, "")),
        "tab" => Some(("Tab", "Tab", 9, "\t")),
        "escape" => Some(("Escape", "Escape", 27, "")),
        "space" => Some((" ", "Space", 32, " ")),
        "up" => Some(("ArrowUp", "ArrowUp", 38, "")),
        "down" => Some(("ArrowDown", "ArrowDown", 40, "")),
        "left" => Some(("ArrowLeft", "ArrowLeft", 37, "")),
        "right" => Some(("ArrowRight", "ArrowRight", 39, "")),
        "home" => Some(("Home", "Home", 36, "")),
        "end" => Some(("End", "End", 35, "")),
        "pageup" => Some(("PageUp", "PageUp", 33, "")),
        "pagedown" => Some(("PageDown", "PageDown", 34, "")),
        _ => None,
    }
}

impl SurfaceView for BrowserSurface {
    fn set_context(&mut self, ctx: &SurfaceContext, window: &mut Window, cx: &mut Context<Self>) {
        if self.machine == ctx.machine {
            return;
        }
        self.machine = ctx.machine.clone();
        self.error = None;
        self.opening_local = false;
        self.open_local_error = None;
        self._open_local_error_task = None;
        self.tunnel_route = None;
        self.tunnel_connecting = false;
        self.tunnel_generation = self.tunnel_generation.wrapping_add(1);
        self.prefer_remote_stream = false;
        self.dev_ports.clear();
        self.current_url.clear();
        self.address
            .update(cx, |address, cx| address.set_value(String::new(), window, cx));
        if self.machine.is_some() {
            self.hide_webview(cx);
            self.webview = None;
            self._url_updates = None;
            self.connect_remote(None, window, cx);
        } else {
            self.reset_remote(cx);
            self.load_local_dev_ports(cx);
        }
        cx.notify();
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        self.update_webview_visibility(window, cx);
    }

    fn set_occluded(&mut self, occluded: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.occluded = occluded;
        self.update_webview_visibility(window, cx);
    }

    fn open_url(&mut self, url: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.load(url, window, cx);
    }
}

impl Render for BrowserSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let is_remote = self.machine.is_some();
        let using_webview = !is_remote || self.tunnel_route.is_some();
        self.update_webview_visibility(window, cx);
        let placeholder = t("Search or enter a URL");
        if self.placeholder != placeholder {
            self.placeholder = placeholder;
            self.address.update(cx, |address, cx| address.set_placeholder(placeholder, window, cx));
        }
        let has_page = if is_remote {
            self.remote_has_page || self.tunnel_route.is_some() || self.tunnel_connecting
        } else {
            self.webview.is_some()
        };
        let can_back = if using_webview { self.webview.is_some() } else { self.remote_can_back };
        let can_forward = if using_webview { self.webview.is_some() } else { self.remote_can_forward };
        let open_local_url = (!self.current_url.is_empty()).then(|| self.current_url.clone());
        let show_mode_toggle = is_remote && crate::browser_host::is_loopback_url(&self.current_url);

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(40.))
                    .flex_none()
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("browser-back")
                            .ghost()
                            .xsmall()
                            .app_icon(IconName::ArrowLeft)
                            .disabled(!can_back)
                            .on_click(cx.listener(|this, _, _, cx| this.navigate(true, cx))),
                    )
                    .child(
                        Button::new("browser-forward")
                            .ghost()
                            .xsmall()
                            .app_icon(IconName::ArrowRight)
                            .disabled(!can_forward)
                            .on_click(cx.listener(|this, _, _, cx| this.navigate(false, cx))),
                    )
                    .child(
                        Button::new("browser-reload")
                            .ghost()
                            .xsmall()
                            .app_icon(IconName::RotateCw)
                            .disabled(!has_page && !is_remote)
                            .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .mx_1()
                            .px_2()
                            .rounded_md()
                            .bg(theme.secondary)
                            .text_size(TEXT)
                            .child(Input::new(&self.address).text_size(TEXT).appearance(false).small()),
                    )
                    .when(show_mode_toggle, |this| {
                        let in_native = self.tunnel_route.is_some();
                        this.child(
                            Button::new("browser-render-mode")
                                .ghost()
                                .xsmall()
                                .disabled(self.tunnel_connecting)
                                .text_color(if in_native { theme.foreground } else { theme.muted_foreground })
                                .app_icon(if in_native { IconName::Monitor } else { IconName::Globe })
                                .on_click(cx.listener(|this, _, window, cx| this.toggle_remote_render_mode(window, cx)))
                                .app_tooltip(if in_native {
                                    t("Switch to remote browser stream")
                                } else {
                                    t("Switch to native HD view")
                                }),
                        )
                    })
                    .when_some(open_local_url.filter(|_| is_remote), |this, _| {
                        this.child(
                            Button::new("browser-open-local")
                                .ghost()
                                .xsmall()
                                .disabled(self.opening_local)
                                .text_color(theme.muted_foreground)
                                .app_icon(IconName::ExternalLink)
                                .on_click(cx.listener(|this, _, window, cx| this.open_in_local_browser(window, cx)))
                                .app_tooltip(t("Open in local browser")),
                        )
                    }),
            )
            .when_some(self.open_local_error.clone(), |this, notice| {
                this.child(
                    div()
                        .flex_none()
                        .px_3()
                        .py_1()
                        .bg(theme.danger.opacity(0.1))
                        .border_b_1()
                        .border_color(theme.danger.opacity(0.25))
                        .text_size(px(12.))
                        .text_color(theme.danger)
                        .child(notice),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .map(|this| {
                        if using_webview {
                            match (&self.webview, &self.error) {
                                (_, Some(err)) => this.child(empty_state(err.clone(), cx)),
                                (Some(webview), None) => this.child(webview.clone()),
                                (None, None) => this.child(self.render_start(cx)),
                            }
                        } else if self.tunnel_connecting {
                            this.child(empty_state(t("Forwarding remote port…"), cx))
                        } else {
                            this.child(self.render_remote_viewport(cx))
                        }
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_frame_to_bgra, normalize_local_webview_url, to_url};

    #[test]
    fn normalizes_unspecified_bind_addresses_for_local_webview() {
        assert_eq!(
            normalize_local_webview_url("http://0.0.0.0:8000/api?x=1"),
            "http://127.0.0.1:8000/api?x=1"
        );
        assert_eq!(
            normalize_local_webview_url("http://[::]:18955/"),
            "http://localhost:18955/"
        );
        assert_eq!(
            normalize_local_webview_url("http://localhost:18955"),
            "http://localhost:18955"
        );
    }

    #[test]
    fn typed_addresses_become_urls() {
        assert_eq!(to_url("localhost:3000"), "http://localhost:3000");
        assert_eq!(to_url("127.0.0.1:8080/x"), "http://127.0.0.1:8080/x");
        assert_eq!(to_url("github.com/a"), "https://github.com/a");
        assert_eq!(to_url("https://x.dev"), "https://x.dev");
        assert_eq!(to_url("rust gpui"), "https://www.google.com/search?q=rust+gpui");
    }

    #[test]
    fn decodes_both_jpeg_and_png_frames() {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([220, 40, 40, 255]));
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img.clone())
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        assert!(decode_frame_to_bgra(&png_bytes).is_some());

        let mut jpg_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image::DynamicImage::ImageRgba8(img).to_rgb8())
            .write_to(&mut std::io::Cursor::new(&mut jpg_bytes), image::ImageFormat::Jpeg)
            .unwrap();
        assert!(decode_frame_to_bgra(&jpg_bytes).is_some());
    }
}
