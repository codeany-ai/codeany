//! Remote browser host: runs a persistent headless Chromium instance on this
//! machine (macOS, Windows, or headless Linux VPS) and streams interactive CDP
//! screencast frames + input events over WebSocket so another device's CodeAny
//! Browser panel can view and control this machine's browser directly.
//!
//! Wire protocol (one WebSocket connection = one Chromium tab):
//! - Client → Host (JSON text):
//!   - `{"op":"open","width":900,"height":640,"dpr":2.0,"supports_png":true,"url":"https://..."}` (first message)
//!   - `{"op":"navigate","url":"..."}`
//!   - `{"op":"back"}` | `{"op":"forward"}` | `{"op":"reload"}`
//!   - `{"op":"resize","width":...,"height":...,"dpr":...}`
//!   - `{"op":"mouse","kind":"move"|"down"|"up","x":...,"y":...,"button":"left"|"right"|"middle","clicks":1,"modifiers":0}`
//!   - `{"op":"wheel","x":...,"y":...,"dx":...,"dy":...,"modifiers":0}`
//!   - `{"op":"key","kind":"down"|"up","key":"Enter","code":"Enter","text":"","key_code":13,"modifiers":0}`
//!   - `{"op":"text","text":"..."}`
//!   - `{"op":"ports"}`
//! - Host → Client:
//!   - Binary frame: raw JPEG bytes of a `Page.screencastFrame`, or raw lossless PNG bytes of a sharp idle `Page.captureScreenshot` (when `supports_png` is set)
//!   - JSON text:
//!     - `{"event":"ready","url":"...","title":"...","ports":[...]}`
//!     - `{"event":"navigated","url":"...","title":"...","can_back":bool,"can_forward":bool}`
//!     - `{"event":"ports","ports":[...]}`
//!     - `{"event":"error","message":"..."}`
//!
//! Loopback TCP port-forwarding tunnel (reuses the same authenticated service):
//! - Client → Host (first message): `{"op":"tunnel","port":3000}`
//! - Host → Client: `{"event":"tunnel_ready","port":3000}`
//! - Subsequent binary frames multiplex TCP streams to the host's loopback port:
//!   `[stream_id: u32 BE][kind: u8][payload...]` (`1=OPEN, 2=DATA, 3=EOF, 4=CLOSE`).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    sync::{Mutex, mpsc, watch},
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use url::{Host, Url};

/// The service another device asks for over peer/relay/SSH.
pub const SERVICE: &str = "codeany.browser";

/// Dev-server ports surfaced on the remote Browser start page.
const DEV_PORTS: &[u16] = &[3000, 3001, 4000, 4200, 4321, 5000, 5173, 5174, 8000, 8080, 8787, 8888];

const TUNNEL_FRAME_OPEN: u8 = 1;
const TUNNEL_FRAME_DATA: u8 = 2;
const TUNNEL_FRAME_EOF: u8 = 3;
const TUNNEL_FRAME_CLOSE: u8 = 4;
const TUNNEL_CHUNK_SIZE: usize = 32 * 1024;
const TUNNEL_PING_INTERVAL: Duration = Duration::from_secs(30);
const SCREENCAST_JPEG_QUALITY: u32 = 90;
const SCREENCAST_MAX_WIDTH: f64 = 3840.0;
const SCREENCAST_MAX_HEIGHT: f64 = 2400.0;
const IDLE_SHARP_PNG_DELAY: Duration = Duration::from_millis(220);

static URL: Mutex<Option<String>> = Mutex::const_new(None);
static CHROMIUM: Mutex<Option<ChromiumDaemon>> = Mutex::const_new(None);
static PORT_FORWARDS: Mutex<Option<HashMap<(String, u16), ActiveForward>>> = Mutex::const_new(None);

struct ChromiumDaemon {
    port: u16,
    child: Child,
    ua_override: Option<Value>,
}

/// The local WebSocket URL of this device's browser streaming service, started on first use.
pub async fn server_url() -> Result<String> {
    let mut started = URL.lock().await;
    if let Some(url) = started.clone() {
        return Ok(url);
    }
    let runtime = crate::agl_bridge::runtime();
    let listener = runtime.spawn(TcpListener::bind(("127.0.0.1", 0))).await??;
    let port = listener.local_addr()?.port();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let url = format!("ws://127.0.0.1:{port}/browser?token={token}");
    runtime.spawn(async move {
        loop {
            let (socket, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(err) => {
                    eprintln!("codeany: browser listener accept error: {err}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let token = token.clone();
            tokio::spawn(async move {
                use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
                let check = |req: &Request, resp: Response| {
                    let ok = req
                        .uri()
                        .query()
                        .is_some_and(|q| q.split('&').any(|kv| kv == format!("token={token}")));
                    if ok {
                        Ok(resp)
                    } else {
                        let mut refused = ErrorResponse::new(None);
                        *refused.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                        Err(refused)
                    }
                };
                if let Ok(ws) = tokio_tungstenite::accept_hdr_async(socket, check).await {
                    serve(ws).await;
                }
            });
        }
    });
    *started = Some(url.clone());
    Ok(url)
}

/// Serve one remote browser session over an already-authenticated WebSocket
/// (used by both [`server_url`] and `/browser` on [`crate::sync`]).
pub async fn serve(mut ws: WebSocketStream<TcpStream>) {
    let first = tokio::time::timeout(Duration::from_secs(15), ws.next()).await;
    let Ok(Some(Ok(Message::Text(text)))) = first else {
        return;
    };
    let req: Value = serde_json::from_str(&text).unwrap_or_default();
    match req["op"].as_str() {
        Some("open") => {}
        Some("tunnel") => {
            let port = req["port"]
                .as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(0);
            serve_tcp_tunnel(ws, port).await;
            return;
        }
        _ => {
            let _ = send_json(&mut ws, json!({ "event": "error", "message": "expected open request" })).await;
            return;
        }
    }

    let width = req["width"].as_u64().unwrap_or(960).clamp(240, 2560) as u32;
    let height = req["height"].as_u64().unwrap_or(720).clamp(200, 2000) as u32;
    let dpr = req["dpr"].as_f64().unwrap_or(1.0).clamp(1.0, 2.0);
    let supports_png = req["supports_png"].as_bool().unwrap_or(false);
    let initial_url = req["url"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let ports = tokio::task::spawn_blocking(listening_dev_ports).await.unwrap_or_default();

    let port = match ensure_chromium().await {
        Ok(port) => port,
        Err(err) => {
            let _ = send_json(&mut ws, json!({ "event": "ports", "ports": ports })).await;
            let _ = send_json(&mut ws, json!({ "event": "error", "message": format!("{err:#}") })).await;
            return;
        }
    };

    let ua_override = user_agent_override(port).await;

    let (target_id, cdp_url) = match create_page_target(port).await {
        Ok(target) => target,
        Err(err) => {
            let _ = send_json(&mut ws, json!({ "event": "error", "message": format!("{err:#}") })).await;
            return;
        }
    };

    let run_result = run_cdp_session(
        &mut ws,
        &cdp_url,
        width,
        height,
        dpr,
        supports_png,
        initial_url,
        ports,
        ua_override,
    )
    .await;
    if let Err(err) = run_result {
        let _ = send_json(&mut ws, json!({ "event": "error", "message": format!("{err:#}") })).await;
    }
    close_page_target(port, &target_id).await;
}

async fn send_json(ws: &mut WebSocketStream<TcpStream>, value: Value) -> Result<()> {
    ws.send(Message::Text(value.to_string().into())).await?;
    Ok(())
}

type CdpSink = futures::stream::SplitSink<
    WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    Message,
>;

async fn send_cdp(tx: &mut CdpSink, next_id: &mut u64, method: &str, params: Value) -> Result<u64> {
    let id = *next_id;
    *next_id += 1;
    let payload = json!({ "id": id, "method": method, "params": params }).to_string();
    tx.send(Message::Text(payload.into())).await?;
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
async fn run_cdp_session(
    client_ws: &mut WebSocketStream<TcpStream>,
    cdp_url: &str,
    mut width: u32,
    mut height: u32,
    mut dpr: f64,
    supports_png: bool,
    initial_url: Option<String>,
    ports: Vec<u16>,
    ua_override: Option<Value>,
) -> Result<()> {
    let (cdp_ws, _) = tokio_tungstenite::connect_async(cdp_url)
        .await
        .context("failed to attach to Chromium CDP page")?;
    let (mut cdp_tx, mut cdp_rx) = cdp_ws.split();

    let mut next_id: u64 = 1;
    let mut pending_nav_action: HashMap<u64, i64> = HashMap::new(); // id -> delta (-1 back, +1 forward, 0 state sync)
    let mut frame_generation: u64 = 0;
    let mut pending_sharp_png: Option<(u64, u64)> = None; // (cdp_id, generation)
    let mut sharp_armed = false;
    let sharp_sleep = tokio::time::sleep(Duration::from_secs(3600));
    tokio::pin!(sharp_sleep);

    send_cdp(&mut cdp_tx, &mut next_id, "Page.enable", json!({})).await?;
    send_cdp(&mut cdp_tx, &mut next_id, "Runtime.enable", json!({})).await?;
    if let Some(ua_params) = ua_override {
        let _ = send_cdp(&mut cdp_tx, &mut next_id, "Emulation.setUserAgentOverride", ua_params).await;
    }
    apply_viewport(&mut cdp_tx, &mut next_id, width, height, dpr).await?;

    let ready_url = initial_url.clone().unwrap_or_default();
    send_json(
        client_ws,
        json!({
            "event": "ready",
            "url": ready_url,
            "title": "",
            "ports": ports,
        }),
    )
    .await?;

    if let Some(url) = initial_url {
        send_cdp(&mut cdp_tx, &mut next_id, "Page.navigate", json!({ "url": url })).await?;
    }

    let mut current_url = String::new();
    let mut current_title = String::new();

    loop {
        tokio::select! {
            _ = &mut sharp_sleep, if supports_png && sharp_armed && pending_sharp_png.is_none() => {
                sharp_armed = false;
                if let Ok(id) = send_cdp(
                    &mut cdp_tx,
                    &mut next_id,
                    "Page.captureScreenshot",
                    json!({ "format": "png", "fromSurface": true }),
                )
                .await
                {
                    pending_sharp_png = Some((id, frame_generation));
                }
            }
            client_msg = client_ws.next() => {
                let Some(Ok(msg)) = client_msg else { break };
                let Message::Text(text) = msg else { continue };
                let Ok(cmd) = serde_json::from_str::<Value>(&text) else { continue };
                match cmd["op"].as_str().unwrap_or("") {
                    "navigate" => {
                        if let Some(url) = cmd["url"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            frame_generation = frame_generation.wrapping_add(1);
                            let _ = send_cdp(&mut cdp_tx, &mut next_id, "Page.navigate", json!({ "url": url })).await;
                        }
                    }
                    "back" => {
                        frame_generation = frame_generation.wrapping_add(1);
                        if let Ok(id) = send_cdp(&mut cdp_tx, &mut next_id, "Page.getNavigationHistory", json!({})).await {
                            pending_nav_action.insert(id, -1);
                        }
                    }
                    "forward" => {
                        frame_generation = frame_generation.wrapping_add(1);
                        if let Ok(id) = send_cdp(&mut cdp_tx, &mut next_id, "Page.getNavigationHistory", json!({})).await {
                            pending_nav_action.insert(id, 1);
                        }
                    }
                    "reload" => {
                        frame_generation = frame_generation.wrapping_add(1);
                        let _ = send_cdp(&mut cdp_tx, &mut next_id, "Page.reload", json!({})).await;
                    }
                    "resize" => {
                        let w = cmd["width"].as_u64().unwrap_or(width as u64).clamp(240, 2560) as u32;
                        let h = cmd["height"].as_u64().unwrap_or(height as u64).clamp(200, 2000) as u32;
                        let d = cmd["dpr"].as_f64().unwrap_or(dpr).clamp(1.0, 2.0);
                        if w != width || h != height || (d - dpr).abs() > 0.05 {
                            width = w;
                            height = h;
                            dpr = d;
                            frame_generation = frame_generation.wrapping_add(1);
                            let _ = apply_viewport(&mut cdp_tx, &mut next_id, width, height, dpr).await;
                            if supports_png {
                                sharp_sleep.as_mut().reset(tokio::time::Instant::now() + IDLE_SHARP_PNG_DELAY);
                                sharp_armed = true;
                            }
                        }
                    }
                    "mouse" => {
                        let kind = match cmd["kind"].as_str().unwrap_or("") {
                            "down" => "mousePressed",
                            "up" => "mouseReleased",
                            _ => "mouseMoved",
                        };
                        let x = cmd["x"].as_f64().unwrap_or(0.0);
                        let y = cmd["y"].as_f64().unwrap_or(0.0);
                        let button = cmd["button"].as_str().unwrap_or("none");
                        let clicks = cmd["clicks"].as_u64().unwrap_or(1);
                        let modifiers = cmd["modifiers"].as_u64().unwrap_or(0);
                        let mut params = json!({
                            "type": kind,
                            "x": x,
                            "y": y,
                            "modifiers": modifiers,
                        });
                        if kind != "mouseMoved" {
                            params["button"] = json!(button);
                            params["clickCount"] = json!(clicks);
                        }
                        let _ = send_cdp(&mut cdp_tx, &mut next_id, "Input.dispatchMouseEvent", params).await;
                    }
                    "wheel" => {
                        let params = json!({
                            "type": "mouseWheel",
                            "x": cmd["x"].as_f64().unwrap_or(0.0),
                            "y": cmd["y"].as_f64().unwrap_or(0.0),
                            "deltaX": cmd["dx"].as_f64().unwrap_or(0.0),
                            "deltaY": cmd["dy"].as_f64().unwrap_or(0.0),
                            "modifiers": cmd["modifiers"].as_u64().unwrap_or(0),
                        });
                        let _ = send_cdp(&mut cdp_tx, &mut next_id, "Input.dispatchMouseEvent", params).await;
                    }
                    "key" => {
                        let kind = match cmd["kind"].as_str().unwrap_or("down") {
                            "up" => "keyUp",
                            _ => "rawKeyDown",
                        };
                        let key = cmd["key"].as_str().unwrap_or("");
                        let code = cmd["code"].as_str().unwrap_or("");
                        let key_code = cmd["key_code"].as_u64().unwrap_or(0);
                        let modifiers = cmd["modifiers"].as_u64().unwrap_or(0);
                        let text = cmd["text"].as_str().unwrap_or("");
                        let mut params = json!({
                            "type": kind,
                            "key": key,
                            "code": code,
                            "windowsVirtualKeyCode": key_code,
                            "nativeVirtualKeyCode": key_code,
                            "modifiers": modifiers,
                        });
                        if !text.is_empty() && kind == "rawKeyDown" {
                            params["type"] = json!("keyDown");
                            params["text"] = json!(text);
                            params["unmodifiedText"] = json!(text);
                        }
                        let _ = send_cdp(&mut cdp_tx, &mut next_id, "Input.dispatchKeyEvent", params).await;
                    }
                    "text" => {
                        if let Some(text) = cmd["text"].as_str().filter(|s| !s.is_empty()) {
                            let _ = send_cdp(&mut cdp_tx, &mut next_id, "Input.insertText", json!({ "text": text })).await;
                        }
                    }
                    "ports" => {
                        let ports = tokio::task::spawn_blocking(listening_dev_ports).await.unwrap_or_default();
                        let _ = send_json(client_ws, json!({ "event": "ports", "ports": ports })).await;
                    }
                    _ => {}
                }
            }
            cdp_msg = cdp_rx.next() => {
                let Some(Ok(msg)) = cdp_msg else { break };
                let Message::Text(text) = msg else { continue };
                let Ok(val) = serde_json::from_str::<Value>(&text) else { continue };

                // Handle responses to our own CDP requests (like Page.getNavigationHistory / Page.captureScreenshot).
                if let Some(id) = val["id"].as_u64() {
                    if let Some((req_id, gen_at_req)) = pending_sharp_png
                        && req_id == id
                    {
                        pending_sharp_png = None;
                        if gen_at_req == frame_generation
                            && let Some(b64) = val["result"]["data"].as_str()
                            && let Ok(png) = base64::engine::general_purpose::STANDARD.decode(b64)
                            && client_ws.send(Message::Binary(png.into())).await.is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    if let Some(delta) = pending_nav_action.remove(&id) {
                        let result = &val["result"];
                        let cur_idx = result["currentIndex"].as_i64().unwrap_or(0);
                        if let Some(entries) = result["entries"].as_array() {
                            if delta != 0 {
                                let target_idx = cur_idx + delta;
                                if target_idx >= 0
                                    && let Some(entry) = entries.get(target_idx as usize)
                                    && let Some(entry_id) = entry["id"].as_i64()
                                {
                                    let _ = send_cdp(
                                        &mut cdp_tx,
                                        &mut next_id,
                                        "Page.navigateToHistoryEntry",
                                        json!({ "entryId": entry_id }),
                                    )
                                    .await;
                                }
                            } else {
                                if let Some(entry) = entries.get(cur_idx.max(0) as usize) {
                                    if let Some(u) = entry["url"].as_str() {
                                        current_url = u.to_string();
                                    }
                                    if let Some(t) = entry["title"].as_str() {
                                        current_title = t.to_string();
                                    }
                                }
                                let can_back = cur_idx > 0;
                                let can_forward = (cur_idx + 1) < entries.len() as i64;
                                let _ = send_json(
                                    client_ws,
                                    json!({
                                        "event": "navigated",
                                        "url": current_url,
                                        "title": current_title,
                                        "can_back": can_back,
                                        "can_forward": can_forward,
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                    continue;
                }

                match val["method"].as_str().unwrap_or("") {
                    "Page.screencastFrame" => {
                        let params = &val["params"];
                        if let Some(session_id) = params["sessionId"].as_i64() {
                            let _ = send_cdp(
                                &mut cdp_tx,
                                &mut next_id,
                                "Page.screencastFrameAck",
                                json!({ "sessionId": session_id }),
                            )
                            .await;
                        }
                        if let Some(b64) = params["data"].as_str()
                            && let Ok(jpeg) = base64::engine::general_purpose::STANDARD.decode(b64)
                        {
                            frame_generation = frame_generation.wrapping_add(1);
                            if supports_png {
                                sharp_sleep.as_mut().reset(tokio::time::Instant::now() + IDLE_SHARP_PNG_DELAY);
                                sharp_armed = true;
                            }
                            if client_ws.send(Message::Binary(jpeg.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    "Page.frameNavigated" => {
                        let frame = &val["params"]["frame"];
                        if frame["parentId"].is_null() {
                            if let Some(url) = frame["url"].as_str() {
                                current_url = url.to_string();
                            }
                            if let Ok(id) = send_cdp(&mut cdp_tx, &mut next_id, "Page.getNavigationHistory", json!({})).await {
                                pending_nav_action.insert(id, 0);
                            }
                        }
                    }
                    "Page.navigatedWithinDocument" | "Page.loadEventFired" => {
                        if let Some(url) = val["params"]["url"].as_str() {
                            current_url = url.to_string();
                        }
                        if supports_png {
                            sharp_sleep.as_mut().reset(tokio::time::Instant::now() + IDLE_SHARP_PNG_DELAY);
                            sharp_armed = true;
                        }
                        if let Ok(id) = send_cdp(&mut cdp_tx, &mut next_id, "Page.getNavigationHistory", json!({})).await {
                            pending_nav_action.insert(id, 0);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let _ = send_cdp(&mut cdp_tx, &mut next_id, "Page.stopScreencast", json!({})).await;
    Ok(())
}

async fn apply_viewport(
    cdp_tx: &mut CdpSink,
    next_id: &mut u64,
    width: u32,
    height: u32,
    dpr: f64,
) -> Result<()> {
    send_cdp(cdp_tx, next_id, "Page.stopScreencast", json!({})).await?;
    send_cdp(
        cdp_tx,
        next_id,
        "Emulation.setDeviceMetricsOverride",
        json!({
            "width": width,
            "height": height,
            "deviceScaleFactor": dpr,
            "mobile": false,
            "screenWidth": width,
            "screenHeight": height,
        }),
    )
    .await?;
    let max_w = ((width as f64) * dpr).round().min(SCREENCAST_MAX_WIDTH) as u32;
    let max_h = ((height as f64) * dpr).round().min(SCREENCAST_MAX_HEIGHT) as u32;
    send_cdp(
        cdp_tx,
        next_id,
        "Page.startScreencast",
        json!({
            "format": "jpeg",
            "quality": SCREENCAST_JPEG_QUALITY,
            "maxWidth": max_w,
            "maxHeight": max_h,
            "everyNthFrame": 1,
        }),
    )
    .await?;
    Ok(())
}

pub(crate) async fn ensure_chromium() -> Result<u16> {
    let mut guard = CHROMIUM.lock().await;
    if let Some(daemon) = guard.as_mut() {
        let alive = matches!(daemon.child.try_wait(), Ok(None));
        if alive && cdp_alive(daemon.port).await {
            return Ok(daemon.port);
        }
        let _ = daemon.child.kill().await;
        *guard = None;
    }

    let bin = find_chromium().ok_or_else(|| {
        if cfg!(target_os = "linux") {
            anyhow!("No Chromium/Chrome found on this server. Install chromium (e.g. `apt install chromium`) or set CODEANY_BROWSER.")
        } else {
            anyhow!("No Chrome, Chromium, or Edge found on this device. Install Chrome or set CODEANY_BROWSER.")
        }
    })?;

    let profile = crate::paths::home().join("browser-profile");
    let _ = std::fs::create_dir_all(&profile);

    let mut cmd = Command::new(&bin);
    cmd.args([
        "--headless=new",
        "--remote-debugging-port=0",
        "--remote-debugging-address=127.0.0.1",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-blink-features=AutomationControlled",
        "--disable-dev-shm-usage",
        "--disable-gpu",
        "--hide-scrollbars",
        "--mute-audio",
        "--force-device-scale-factor=2",
        "--window-size=1280,800",
    ])
    .arg(format!("--user-data-dir={}", profile.display()))
    .arg("about:blank")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    #[cfg(target_os = "linux")]
    if unsafe { libc::geteuid() } == 0 {
        cmd.arg("--no-sandbox");
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to launch browser {}", bin.display()))?;
    let stderr = child.stderr.take().context("missing browser stderr")?;
    let mut lines = BufReader::new(stderr).lines();

    let port = tokio::time::timeout(Duration::from_secs(15), async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some(port) = parse_devtools_port(&line) {
                return Ok(port);
            }
        }
        bail!("Chromium exited before DevTools became ready")
    })
    .await
    .context("timed out waiting for Chromium DevTools")??;

    // Keep draining stderr so Chromium never stalls on a full pipe.
    tokio::spawn(async move {
        while let Ok(Some(_)) = lines.next_line().await {}
    });

    let ua_override = fetch_chromium_version(port)
        .await
        .as_ref()
        .and_then(build_user_agent_override);

    *guard = Some(ChromiumDaemon {
        port,
        child,
        ua_override,
    });
    Ok(port)
}

fn parse_devtools_port(line: &str) -> Option<u16> {
    let idx = line.find("ws://127.0.0.1:")?;
    let rest = &line[idx + "ws://127.0.0.1:".len()..];
    let port_str = rest.split('/').next()?;
    port_str.parse().ok()
}

async fn fetch_chromium_version(port: u16) -> Option<Value> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(2)).build().ok()?;
    let resp = client
        .get(format!("http://127.0.0.1:{port}/json/version"))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

async fn cdp_alive(port: u16) -> bool {
    fetch_chromium_version(port).await.is_some()
}

/// Build `Emulation.setUserAgentOverride` parameters that strip the `HeadlessChrome`
/// token from both `User-Agent` and `Sec-CH-UA` Client Hints so WAFs (e.g. X.com /
/// Cloudflare) do not immediately reject the remote headless Chromium with HTTP 403.
pub(crate) async fn user_agent_override(port: u16) -> Option<Value> {
    {
        let guard = CHROMIUM.lock().await;
        if let Some(daemon) = guard.as_ref()
            && daemon.port == port
            && let Some(ua) = daemon.ua_override.clone()
        {
            return Some(ua);
        }
    }
    let version = fetch_chromium_version(port).await?;
    let ua = build_user_agent_override(&version)?;
    let mut guard = CHROMIUM.lock().await;
    if let Some(daemon) = guard.as_mut()
        && daemon.port == port
    {
        daemon.ua_override = Some(ua.clone());
    }
    Some(ua)
}

fn extract_product_version<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let idx = text.find(prefix)?;
    let rest = &text[idx + prefix.len()..];
    let ver = rest.split_whitespace().next()?;
    (!ver.is_empty()).then_some(ver)
}

fn build_user_agent_override(version_info: &Value) -> Option<Value> {
    let arch = if cfg!(target_arch = "aarch64") { "arm" } else { "x86" };
    let bitness = if cfg!(target_pointer_width = "64") { "64" } else { "32" };
    build_user_agent_override_for(version_info, arch, bitness)
}

fn build_user_agent_override_for(version_info: &Value, arch: &str, bitness: &str) -> Option<Value> {
    let raw_ua = version_info["User-Agent"].as_str()?.trim();
    if raw_ua.is_empty() {
        return None;
    }
    let user_agent = raw_ua
        .replace("HeadlessChrome/", "Chrome/")
        .replace("HeadlessChromium/", "Chromium/")
        .replace("HeadlessEdg/", "Edg/");

    let ua_ver = extract_product_version(&user_agent, "Chrome/")
        .or_else(|| extract_product_version(&user_agent, "Chromium/"));
    let browser_ver = version_info["Browser"]
        .as_str()
        .and_then(|b| b.split_once('/').map(|(_, v)| v.trim()))
        .filter(|v| !v.is_empty());

    // Prefer the full Chromium version from `/json/version`'s `Browser` field when
    // its major version matches the UA (Chrome freezes the UA minor digits to `.0.0.0`).
    let full_version = match (browser_ver, ua_ver) {
        (Some(bv), Some(uv)) if bv.split('.').next() == uv.split('.').next() => bv,
        (Some(bv), None) => bv,
        (_, Some(uv)) => uv,
        (None, None) => "135.0.0.0",
    };
    let major = full_version.split('.').next().unwrap_or("135");

    let (brands, full_version_list) = if let Some(edg_ver) = extract_product_version(&user_agent, "Edg/") {
        let edg_major = edg_ver.split('.').next().unwrap_or(major);
        (
            json!([
                { "brand": "Microsoft Edge", "version": edg_major },
                { "brand": "Chromium", "version": major },
                { "brand": "Not-A.Brand", "version": "24" },
            ]),
            json!([
                { "brand": "Microsoft Edge", "version": edg_ver },
                { "brand": "Chromium", "version": full_version },
                { "brand": "Not-A.Brand", "version": "24.0.0.0" },
            ]),
        )
    } else {
        (
            json!([
                { "brand": "Google Chrome", "version": major },
                { "brand": "Chromium", "version": major },
                { "brand": "Not-A.Brand", "version": "24" },
            ]),
            json!([
                { "brand": "Google Chrome", "version": full_version },
                { "brand": "Chromium", "version": full_version },
                { "brand": "Not-A.Brand", "version": "24.0.0.0" },
            ]),
        )
    };

    let (nav_platform, ch_platform, platform_version) =
        if user_agent.contains("Macintosh") || user_agent.contains("Mac OS X") {
            ("MacIntel", "macOS", "15.0.0")
        } else if user_agent.contains("Windows") {
            ("Win32", "Windows", "15.0.0")
        } else {
            let nav = if user_agent.contains("aarch64") || arch == "arm" {
                "Linux aarch64"
            } else {
                "Linux x86_64"
            };
            (nav, "Linux", "6.6.0")
        };

    Some(json!({
        "userAgent": user_agent,
        "platform": nav_platform,
        "userAgentMetadata": {
            "brands": brands,
            "fullVersionList": full_version_list,
            "fullVersion": full_version,
            "platform": ch_platform,
            "platformVersion": platform_version,
            "architecture": arch,
            "model": "",
            "mobile": false,
            "bitness": bitness,
            "wow64": false,
        }
    }))
}

pub(crate) async fn create_page_target(port: u16) -> Result<(String, String)> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build()?;
    let url = format!("http://127.0.0.1:{port}/json/new?about:blank");
    let resp = match client.put(&url).send().await {
        Ok(r) if r.status().is_success() => r,
        _ => client.get(&url).send().await?,
    };
    let val: Value = resp.error_for_status()?.json().await?;
    let id = val["id"]
        .as_str()
        .context("CDP target missing id")?
        .to_string();
    let ws_url = val["webSocketDebuggerUrl"]
        .as_str()
        .context("CDP target missing webSocketDebuggerUrl")?
        .to_string();
    Ok((id, ws_url))
}

pub(crate) async fn close_page_target(port: u16, target_id: &str) {
    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(2)).build() else {
        return;
    };
    let _ = client
        .get(format!("http://127.0.0.1:{port}/json/close/{target_id}"))
        .send()
        .await;
}

/// Locate a Chromium-based browser on macOS, Linux (including headless VPS and
/// Playwright caches), or Windows.
pub fn find_chromium() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("CODEANY_BROWSER").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(custom);
        if p.is_file() {
            return Some(p);
        }
    }

    #[cfg(target_os = "macos")]
    {
        for app in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Arc.app/Contents/MacOS/Arc",
        ] {
            let p = Path::new(app);
            if p.is_file() {
                return Some(p.to_path_buf());
            }
        }
        for name in ["chromium", "google-chrome"] {
            if let Some(p) = agl::shellenv::which(name) {
                return Some(p);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        for name in [
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
            "microsoft-edge",
            "brave-browser",
        ] {
            if let Some(p) = agl::shellenv::which(name) {
                return Some(p);
            }
        }
        for abs in [
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/snap/bin/chromium",
        ] {
            let p = Path::new(abs);
            if p.is_file() {
                return Some(p.to_path_buf());
            }
        }
        if let Some(p) = find_playwright_chromium() {
            return Some(p);
        }
    }

    #[cfg(target_os = "windows")]
    {
        let roots: Vec<PathBuf> = [
            std::env::var_os("PROGRAMFILES"),
            std::env::var_os("PROGRAMFILES(X86)"),
            std::env::var_os("LOCALAPPDATA"),
        ]
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .collect();
        for root in roots {
            for rel in [
                r"Google\Chrome\Application\chrome.exe",
                r"Microsoft\Edge\Application\msedge.exe",
                r"Chromium\Application\chrome.exe",
                r"BraveSoftware\Brave-Browser\Application\brave.exe",
            ] {
                let p = root.join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }

    None
}

#[cfg(target_os = "linux")]
fn find_playwright_chromium() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let cache = PathBuf::from(home).join(".cache/ms-playwright");
    let entries = std::fs::read_dir(cache).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("chromium"))
        })
        .collect();
    dirs.sort();
    for dir in dirs.into_iter().rev() {
        for rel in ["chrome-linux/chrome", "chrome-linux64/chrome", "chrome-linux/headless_shell"] {
            let candidate = dir.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Dev-server ports listening on this host (works on macOS, Linux VPS, and Windows).
pub fn listening_dev_ports() -> Vec<u16> {
    let mut ports = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = crate::command("lsof")
            .args(["-nP", "-iTCP", "-sTCP:LISTEN", "-Fn"])
            .output()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Some(port) = line
                    .strip_prefix('n')
                    .and_then(|s| s.rsplit(':').next())
                    .and_then(|p| p.parse::<u16>().ok())
                    && DEV_PORTS.contains(&port)
                {
                    ports.push(port);
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = crate::command("ss").args(["-tlnH"]).output() {
            for port in parse_ss_ports(&String::from_utf8_lossy(&out.stdout)) {
                if DEV_PORTS.contains(&port) {
                    ports.push(port);
                }
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(out) = crate::command("netstat").args(["-ano", "-p", "TCP"]).output() {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if line.contains("LISTENING") {
                    if let Some(addr) = line.split_whitespace().nth(1)
                        && let Some(port) = addr.rsplit(':').next().and_then(|p| p.parse::<u16>().ok())
                        && DEV_PORTS.contains(&port)
                    {
                        ports.push(port);
                    }
                }
            }
        }
    }
    ports.sort_unstable();
    ports.dedup();
    ports
}

#[cfg(any(target_os = "linux", test))]
fn parse_ss_ports(stdout: &str) -> Vec<u16> {
    stdout
        .lines()
        .filter_map(|line| {
            let local_addr = line.split_whitespace().nth(3)?;
            local_addr.rsplit(':').next()?.parse::<u16>().ok()
        })
        .collect()
}

// ---- Multiplexed loopback TCP port forwarding -------------------------------

type TunnelStreams = Arc<std::sync::Mutex<HashMap<u32, mpsc::Sender<TunnelMsg>>>>;

enum TunnelMsg {
    Data(Vec<u8>),
    Eof,
    Close,
}

fn encode_tunnel_frame(stream_id: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.extend_from_slice(&stream_id.to_be_bytes());
    buf.push(kind);
    buf.extend_from_slice(payload);
    buf
}

fn decode_tunnel_frame(bytes: &[u8]) -> Option<(u32, u8, &[u8])> {
    if bytes.len() < 5 {
        return None;
    }
    let stream_id = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let kind = bytes[4];
    Some((stream_id, kind, &bytes[5..]))
}

async fn connect_loopback(port: u16) -> Result<TcpStream> {
    match TcpStream::connect(("127.0.0.1", port)).await {
        Ok(stream) => Ok(stream),
        Err(v4_err) => TcpStream::connect(("::1", port))
            .await
            .with_context(|| format!("connect loopback port {port} (v4: {v4_err})")),
    }
}

async fn pump_tcp_stream(
    stream_id: u32,
    tcp: TcpStream,
    mut rx: mpsc::Receiver<TunnelMsg>,
    out_tx: mpsc::Sender<Message>,
    streams: TunnelStreams,
) {
    let _ = tcp.set_nodelay(true);
    let (mut rd, mut wr) = tcp.into_split();
    let (abort_tx, mut abort_rd) = watch::channel(false);
    let mut abort_wr = abort_rd.clone();

    let out_for_rd = out_tx.clone();
    let abort_for_rd = &abort_tx;
    let reader = async move {
        let mut buf = vec![0u8; TUNNEL_CHUNK_SIZE];
        loop {
            let read_res = tokio::select! {
                biased;
                _ = abort_rd.wait_for(|&v| v) => break,
                res = rd.read(&mut buf) => res,
            };
            match read_res {
                Ok(0) => {
                    let _ = out_for_rd
                        .send(Message::Binary(encode_tunnel_frame(stream_id, TUNNEL_FRAME_EOF, &[]).into()))
                        .await;
                    break;
                }
                Ok(n) => {
                    if out_for_rd
                        .send(Message::Binary(encode_tunnel_frame(stream_id, TUNNEL_FRAME_DATA, &buf[..n]).into()))
                        .await
                        .is_err()
                    {
                        let _ = abort_for_rd.send(true);
                        break;
                    }
                }
                Err(_) => {
                    let _ = out_for_rd
                        .try_send(Message::Binary(encode_tunnel_frame(stream_id, TUNNEL_FRAME_CLOSE, &[]).into()));
                    let _ = abort_for_rd.send(true);
                    break;
                }
            }
        }
    };

    let abort_for_wr = &abort_tx;
    let writer = async move {
        loop {
            let msg = tokio::select! {
                biased;
                _ = abort_wr.wait_for(|&v| v) => break,
                msg = rx.recv() => msg,
            };
            match msg {
                Some(TunnelMsg::Data(data)) => {
                    if wr.write_all(&data).await.is_err() {
                        let _ = out_tx
                            .try_send(Message::Binary(encode_tunnel_frame(stream_id, TUNNEL_FRAME_CLOSE, &[]).into()));
                        let _ = abort_for_wr.send(true);
                        break;
                    }
                }
                Some(TunnelMsg::Eof) => {
                    let _ = wr.shutdown().await;
                    break;
                }
                Some(TunnelMsg::Close) | None => {
                    let _ = abort_for_wr.send(true);
                    break;
                }
            }
        }
    };

    tokio::join!(reader, writer);
    streams.lock().unwrap().remove(&stream_id);
}

async fn serve_tcp_tunnel(mut ws: WebSocketStream<TcpStream>, port: u16) {
    if port == 0 {
        let _ = send_json(&mut ws, json!({ "event": "error", "message": "invalid tunnel port" })).await;
        return;
    }
    if send_json(&mut ws, json!({ "event": "tunnel_ready", "port": port })).await.is_err() {
        return;
    }
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(256);
    let streams: TunnelStreams = Arc::new(std::sync::Mutex::new(HashMap::new()));

    let writer_task = tokio::spawn(async move {
        let mut ping = tokio::time::interval(TUNNEL_PING_INTERVAL);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping.tick().await;
        loop {
            tokio::select! {
                msg = out_rx.recv() => {
                    let Some(msg) = msg else { break };
                    if ws_tx.send(msg).await.is_err() {
                        break;
                    }
                }
                _ = ping.tick() => {
                    if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    while let Some(msg) = ws_rx.next().await {
        match msg {
            Ok(Message::Binary(bytes)) => {
                let Some((stream_id, kind, payload)) = decode_tunnel_frame(&bytes) else {
                    continue;
                };
                match kind {
                    TUNNEL_FRAME_OPEN => {
                        let (tx, rx) = mpsc::channel::<TunnelMsg>(256);
                        streams.lock().unwrap().insert(stream_id, tx);
                        let out_tx = out_tx.clone();
                        let streams_for_task = streams.clone();
                        tokio::spawn(async move {
                            match connect_loopback(port).await {
                                Ok(tcp) => {
                                    pump_tcp_stream(stream_id, tcp, rx, out_tx, streams_for_task).await;
                                }
                                Err(_) => {
                                    streams_for_task.lock().unwrap().remove(&stream_id);
                                    let _ = out_tx.try_send(Message::Binary(
                                        encode_tunnel_frame(stream_id, TUNNEL_FRAME_CLOSE, &[]).into(),
                                    ));
                                }
                            }
                        });
                    }
                    TUNNEL_FRAME_DATA => {
                        let tx = streams.lock().unwrap().get(&stream_id).cloned();
                        if let Some(tx) = tx
                            && tokio::time::timeout(
                                Duration::from_secs(15),
                                tx.send(TunnelMsg::Data(payload.to_vec())),
                            )
                            .await
                            .is_err()
                        {
                            streams.lock().unwrap().remove(&stream_id);
                            let _ = out_tx.try_send(Message::Binary(
                                encode_tunnel_frame(stream_id, TUNNEL_FRAME_CLOSE, &[]).into(),
                            ));
                        }
                    }
                    TUNNEL_FRAME_EOF => {
                        let tx = streams.lock().unwrap().get(&stream_id).cloned();
                        if let Some(tx) = tx {
                            let _ = tokio::time::timeout(Duration::from_secs(15), tx.send(TunnelMsg::Eof)).await;
                        }
                    }
                    TUNNEL_FRAME_CLOSE => {
                        if let Some(tx) = streams.lock().unwrap().remove(&stream_id) {
                            let _ = tx.try_send(TunnelMsg::Close);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Message::Close(_)) | Err(_) => break,
            _ => {}
        }
    }

    streams.lock().unwrap().clear();
    writer_task.abort();
}

struct TunnelLink {
    out_tx: mpsc::Sender<Message>,
    streams: TunnelStreams,
    next_id: AtomicU32,
}

struct TunnelClient {
    machine: String,
    remote_port: u16,
    link: Mutex<Option<Arc<TunnelLink>>>,
}

#[derive(Clone)]
struct ActiveForward {
    local_port: u16,
    has_ipv6: bool,
    client: Arc<TunnelClient>,
}

impl TunnelClient {
    fn new(machine: String, remote_port: u16) -> Self {
        Self {
            machine,
            remote_port,
            link: Mutex::new(None),
        }
    }

    async fn ensure_link(&self) -> Result<Arc<TunnelLink>> {
        let mut guard = self.link.lock().await;
        if let Some(existing) = guard.as_ref()
            && !existing.out_tx.is_closed()
        {
            return Ok(existing.clone());
        }
        let ws = crate::agl_bridge::open(Some(&self.machine), SERVICE).await?;
        let link = start_tunnel_link(ws, self.remote_port).await?;
        *guard = Some(link.clone());
        Ok(link)
    }

    async fn handle_local_connection(self: Arc<Self>, tcp: TcpStream) {
        let Ok(link) = self.ensure_link().await else {
            return;
        };
        let mut stream_id = link.next_id.fetch_add(1, Ordering::Relaxed);
        if stream_id == 0 {
            stream_id = link.next_id.fetch_add(1, Ordering::Relaxed);
        }
        let (tx, rx) = mpsc::channel::<TunnelMsg>(256);
        link.streams.lock().unwrap().insert(stream_id, tx);
        if link
            .out_tx
            .send(Message::Binary(encode_tunnel_frame(stream_id, TUNNEL_FRAME_OPEN, &[]).into()))
            .await
            .is_err()
        {
            link.streams.lock().unwrap().remove(&stream_id);
            return;
        }
        pump_tcp_stream(stream_id, tcp, rx, link.out_tx.clone(), link.streams.clone()).await;
    }
}

async fn start_tunnel_link(mut ws: crate::remote::Ws, remote_port: u16) -> Result<Arc<TunnelLink>> {
    let open_msg = json!({ "op": "tunnel", "port": remote_port }).to_string();
    ws.send(Message::Text(open_msg.into()))
        .await
        .context("send tunnel open request")?;
    let reply = tokio::time::timeout(Duration::from_secs(10), ws.next())
        .await
        .map_err(|_| anyhow!("remote port forward timed out"))?;
    match reply {
        Some(Ok(Message::Text(text))) => {
            let val: Value = serde_json::from_str(&text).unwrap_or_default();
            match val["event"].as_str() {
                Some("tunnel_ready") => {}
                Some("error") => {
                    let msg = val["message"].as_str().unwrap_or("tunnel failed");
                    if msg.contains("expected open request") {
                        bail!(crate::i18n::t(
                            "The remote device needs to be updated to open localhost pages in your local browser."
                        ));
                    }
                    bail!("{msg}");
                }
                _ => bail!("unexpected tunnel handshake response"),
            }
        }
        Some(Err(err)) => return Err(err.into()),
        _ => bail!("remote tunnel closed during handshake"),
    }

    let (mut ws_tx, mut ws_rx) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(256);
    let streams: TunnelStreams = Arc::new(std::sync::Mutex::new(HashMap::new()));
    let link = Arc::new(TunnelLink {
        out_tx: out_tx.clone(),
        streams: streams.clone(),
        next_id: AtomicU32::new(1),
    });

    tokio::spawn(async move {
        let mut ping = tokio::time::interval(TUNNEL_PING_INTERVAL);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping.tick().await;

        let writer = async move {
            loop {
                tokio::select! {
                    msg = out_rx.recv() => {
                        let Some(msg) = msg else { break };
                        if ws_tx.send(msg).await.is_err() {
                            break;
                        }
                    }
                    _ = ping.tick() => {
                        if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                            break;
                        }
                    }
                }
            }
        };

        let streams_for_rd = streams.clone();
        let reader = async move {
            while let Some(msg) = ws_rx.next().await {
                match msg {
                    Ok(Message::Binary(bytes)) => {
                        let Some((stream_id, kind, payload)) = decode_tunnel_frame(&bytes) else {
                            continue;
                        };
                        match kind {
                            TUNNEL_FRAME_DATA => {
                                let tx = streams_for_rd.lock().unwrap().get(&stream_id).cloned();
                                if let Some(tx) = tx
                                    && tokio::time::timeout(
                                        Duration::from_secs(15),
                                        tx.send(TunnelMsg::Data(payload.to_vec())),
                                    )
                                    .await
                                    .is_err()
                                {
                                    streams_for_rd.lock().unwrap().remove(&stream_id);
                                    let _ = out_tx.try_send(Message::Binary(
                                        encode_tunnel_frame(stream_id, TUNNEL_FRAME_CLOSE, &[]).into(),
                                    ));
                                }
                            }
                            TUNNEL_FRAME_EOF => {
                                let tx = streams_for_rd.lock().unwrap().get(&stream_id).cloned();
                                if let Some(tx) = tx {
                                    let _ =
                                        tokio::time::timeout(Duration::from_secs(15), tx.send(TunnelMsg::Eof)).await;
                                }
                            }
                            TUNNEL_FRAME_CLOSE => {
                                if let Some(tx) = streams_for_rd.lock().unwrap().remove(&stream_id) {
                                    let _ = tx.try_send(TunnelMsg::Close);
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
        };

        tokio::select! {
            _ = writer => {}
            _ = reader => {}
        }
        streams.lock().unwrap().clear();
    });

    Ok(link)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopbackHostKind {
    Localhost,
    SubLocalhost,
    Ipv4Loopback,
    UnspecifiedOrV6,
}

struct LoopbackTarget {
    parsed: Url,
    remote_port: u16,
    host_kind: LoopbackHostKind,
}

fn parse_loopback_target(raw: &str) -> Option<LoopbackTarget> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host_kind = match parsed.host()? {
        Host::Domain(domain) => {
            let lower = domain.to_ascii_lowercase();
            if lower == "localhost" {
                LoopbackHostKind::Localhost
            } else if lower.ends_with(".localhost") {
                LoopbackHostKind::SubLocalhost
            } else {
                return None;
            }
        }
        Host::Ipv4(ip) if ip.is_loopback() => LoopbackHostKind::Ipv4Loopback,
        Host::Ipv4(ip) if ip.is_unspecified() => LoopbackHostKind::UnspecifiedOrV6,
        Host::Ipv6(ip) if ip.is_loopback() || ip.is_unspecified() => LoopbackHostKind::UnspecifiedOrV6,
        _ => return None,
    };
    let remote_port = parsed.port_or_known_default()?;
    Some(LoopbackTarget {
        parsed,
        remote_port,
        host_kind,
    })
}

fn rewrite_loopback_url(target: &LoopbackTarget, local_port: u16, has_ipv6: bool) -> String {
    let mut url = target.parsed.clone();
    match target.host_kind {
        LoopbackHostKind::Localhost | LoopbackHostKind::UnspecifiedOrV6 => {
            let host = if has_ipv6 { "localhost" } else { "127.0.0.1" };
            let _ = url.set_host(Some(host));
        }
        LoopbackHostKind::SubLocalhost | LoopbackHostKind::Ipv4Loopback => {}
    }
    let _ = url.set_port(Some(local_port));
    url.into()
}

/// A resolved local port-forwarded URL for a remote loopback target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalBrowserUrl {
    pub local_url: String,
    pub remote_port: u16,
    pub local_port: u16,
}

/// Whether `raw` points to a loopback address (e.g. `http://localhost:3000`)
/// that requires port forwarding to open from another machine's local browser.
pub fn is_loopback_url(raw: &str) -> bool {
    parse_loopback_target(raw).is_some()
}

/// Extract the canonical host string of a loopback URL (e.g. `"localhost"`, `"127.0.0.1"`).
pub fn loopback_host(raw: &str) -> Option<String> {
    let target = parse_loopback_target(raw)?;
    Some(match target.host_kind {
        LoopbackHostKind::Localhost | LoopbackHostKind::UnspecifiedOrV6 => "localhost".to_string(),
        LoopbackHostKind::SubLocalhost | LoopbackHostKind::Ipv4Loopback => {
            target.parsed.host_str().unwrap_or("localhost").to_string()
        }
    })
}

/// Rewrite a locally forwarded URL (e.g. `http://localhost:54321/path`) back
/// to the remote display URL (`http://localhost:18051/path`) when it targets `local_port`.
pub fn unrewrite_loopback_url(
    local_url: &str,
    local_port: u16,
    remote_port: u16,
    preferred_host: Option<&str>,
) -> String {
    let Some(target) = parse_loopback_target(local_url) else {
        return local_url.to_string();
    };
    if target.remote_port != local_port {
        return local_url.to_string();
    }
    let mut url = target.parsed;
    if let Some(host) = preferred_host
        && !matches!(target.host_kind, LoopbackHostKind::SubLocalhost)
    {
        let _ = url.set_host(Some(host));
    }
    let _ = url.set_port(Some(remote_port));
    url.into()
}

/// Prefer binding the same local port as the remote dev server (when non-privileged and free
/// on both IPv4 and IPv6) so OAuth callbacks, CORS origins, and absolute localhost links work
/// seamlessly; otherwise fall back to an ephemeral local port.
async fn bind_local_forward_listeners(preferred_port: u16) -> Result<(TcpListener, Option<TcpListener>, u16)> {
    if preferred_port >= 1024
        && let Ok(v4) = TcpListener::bind(("127.0.0.1", preferred_port)).await
    {
        match TcpListener::bind(("::1", preferred_port)).await {
            Ok(v6) => return Ok((v4, Some(v6), preferred_port)),
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
                // Another local server already listens on `[::1]:preferred_port`.
                // Drop v4 and use an ephemeral port so `localhost` never hits the wrong server.
                drop(v4);
            }
            Err(_) => return Ok((v4, None, preferred_port)),
        }
    }
    let v4 = TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("bind local port-forward listener")?;
    let local_port = v4.local_addr()?.port();
    let v6 = TcpListener::bind(("::1", local_port)).await.ok();
    Ok((v4, v6, local_port))
}

fn spawn_forward_accept_loop(listener: TcpListener, client: Arc<TunnelClient>) {
    tokio::spawn(async move {
        loop {
            let (tcp, _) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let client = client.clone();
            tokio::spawn(async move {
                client.handle_local_connection(tcp).await;
            });
        }
    });
}

/// Forward a remote loopback URL to a local listening port, returning both the local URL
/// and the `(remote_port, local_port)` mapping. Returns `Ok(None)` for non-loopback URLs.
pub async fn resolve_local_browser_forward(machine: &str, raw: &str) -> Result<Option<LocalBrowserUrl>> {
    let Some(target) = parse_loopback_target(raw) else {
        return Ok(None);
    };
    let key = (machine.to_string(), target.remote_port);
    let existing = {
        let guard = PORT_FORWARDS.lock().await;
        guard.as_ref().and_then(|map| map.get(&key).cloned())
    };
    if let Some(forward) = existing {
        forward.client.ensure_link().await?;
        return Ok(Some(LocalBrowserUrl {
            local_url: rewrite_loopback_url(&target, forward.local_port, forward.has_ipv6),
            remote_port: target.remote_port,
            local_port: forward.local_port,
        }));
    }

    let client = Arc::new(TunnelClient::new(machine.to_string(), target.remote_port));
    client.ensure_link().await?;

    let (v4, v6, local_port) = bind_local_forward_listeners(target.remote_port).await?;
    let has_ipv6 = v6.is_some();

    spawn_forward_accept_loop(v4, client.clone());
    if let Some(v6_listener) = v6 {
        spawn_forward_accept_loop(v6_listener, client.clone());
    }

    let forward = ActiveForward {
        local_port,
        has_ipv6,
        client,
    };
    let mut guard = PORT_FORWARDS.lock().await;
    guard.get_or_insert_with(HashMap::new).insert(key, forward);

    Ok(Some(LocalBrowserUrl {
        local_url: rewrite_loopback_url(&target, local_port, has_ipv6),
        remote_port: target.remote_port,
        local_port,
    }))
}

/// Return a URL openable in the local system browser for `raw` on `machine`.
/// Public URLs are returned unchanged; loopback URLs (`localhost`, `127.0.0.1`,
/// `[::1]`, `0.0.0.0`) are forwarded through a multiplexed local TCP tunnel.
pub async fn resolve_local_browser_url(machine: &str, raw: &str) -> Result<String> {
    match resolve_local_browser_forward(machine, raw).await? {
        Some(fwd) => Ok(fwd.local_url),
        None => Ok(raw.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        TUNNEL_FRAME_DATA, TUNNEL_FRAME_OPEN, bind_local_forward_listeners, build_user_agent_override_for,
        decode_tunnel_frame, encode_tunnel_frame, is_loopback_url, loopback_host, parse_devtools_port,
        parse_loopback_target, parse_ss_ports, pump_tcp_stream, rewrite_loopback_url, serve, start_tunnel_link,
        unrewrite_loopback_url,
    };
    use serde_json::json;
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn builds_clean_user_agent_override_from_headless_version_info() {
        let mac_ver = json!({
            "Browser": "HeadlessChrome/135.0.7049.84",
            "User-Agent": "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/135.0.0.0 Safari/537.36",
        });
        let mac = build_user_agent_override_for(&mac_ver, "arm", "64").unwrap();
        assert_eq!(
            mac["userAgent"],
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/135.0.0.0 Safari/537.36"
        );
        assert_eq!(mac["platform"], "MacIntel");
        assert_eq!(mac["userAgentMetadata"]["platform"], "macOS");
        assert_eq!(mac["userAgentMetadata"]["architecture"], "arm");
        assert_eq!(mac["userAgentMetadata"]["bitness"], "64");
        assert_eq!(mac["userAgentMetadata"]["fullVersion"], "135.0.7049.84");
        assert_eq!(mac["userAgentMetadata"]["brands"][0]["brand"], "Google Chrome");
        assert_eq!(mac["userAgentMetadata"]["brands"][0]["version"], "135");
        assert!(!mac.to_string().contains("Headless"));

        let linux_ver = json!({
            "Browser": "HeadlessChrome/134.0.6998.165",
            "User-Agent": "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/134.0.6998.165 Safari/537.36",
        });
        let linux = build_user_agent_override_for(&linux_ver, "x86", "64").unwrap();
        assert_eq!(linux["platform"], "Linux x86_64");
        assert_eq!(linux["userAgentMetadata"]["platform"], "Linux");
        assert_eq!(linux["userAgentMetadata"]["architecture"], "x86");
        assert!(!linux.to_string().contains("Headless"));

        let edge_ver = json!({
            "Browser": "HeadlessEdg/134.0.3124.93",
            "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/134.0.0.0 Safari/537.36 Edg/134.0.3124.93",
        });
        let edge = build_user_agent_override_for(&edge_ver, "x86", "64").unwrap();
        assert_eq!(edge["platform"], "Win32");
        assert_eq!(edge["userAgentMetadata"]["platform"], "Windows");
        assert_eq!(edge["userAgentMetadata"]["brands"][0]["brand"], "Microsoft Edge");
        assert!(!edge.to_string().contains("Headless"));

        assert!(build_user_agent_override_for(&json!({}), "x86", "64").is_none());
    }

    #[test]
    fn extracts_devtools_port_from_chromium_stderr() {
        let line = "DevTools listening on ws://127.0.0.1:54321/devtools/browser/abc-123";
        assert_eq!(parse_devtools_port(line), Some(54321));
        assert_eq!(parse_devtools_port("random log line"), None);
    }

    #[test]
    fn parses_linux_ss_listening_ports() {
        let sample = "LISTEN 0 511 127.0.0.1:3000 0.0.0.0:*\nLISTEN 0 128 [::]:5173 [::]:*\n";
        assert_eq!(parse_ss_ports(sample), vec![3000, 5173]);
    }

    #[test]
    fn tunnel_frame_roundtrips() {
        let bytes = encode_tunnel_frame(42, TUNNEL_FRAME_DATA, b"hello");
        assert_eq!(decode_tunnel_frame(&bytes), Some((42, TUNNEL_FRAME_DATA, b"hello".as_slice())));
        assert_eq!(decode_tunnel_frame(&[1, 2, 3, 4]), None);
    }

    #[test]
    fn rewrites_loopback_urls_and_ignores_public_urls() {
        assert!(!is_loopback_url("https://example.com/use-cases"));
        assert!(!is_loopback_url("about:blank"));

        let t1 = parse_loopback_target("http://localhost:3000/use-cases?a=1#top").unwrap();
        assert_eq!(t1.remote_port, 3000);
        assert_eq!(rewrite_loopback_url(&t1, 54321, true), "http://localhost:54321/use-cases?a=1#top");
        assert_eq!(rewrite_loopback_url(&t1, 54321, false), "http://127.0.0.1:54321/use-cases?a=1#top");

        let t2 = parse_loopback_target("http://127.0.0.1:5173/").unwrap();
        assert_eq!(t2.remote_port, 5173);
        assert_eq!(rewrite_loopback_url(&t2, 54321, true), "http://127.0.0.1:54321/");

        let t3 = parse_loopback_target("https://localhost:8443/app").unwrap();
        assert_eq!(t3.remote_port, 8443);
        assert_eq!(rewrite_loopback_url(&t3, 54321, true), "https://localhost:54321/app");

        let t4 = parse_loopback_target("http://0.0.0.0:8000/api").unwrap();
        assert_eq!(rewrite_loopback_url(&t4, 54321, false), "http://127.0.0.1:54321/api");

        let t5 = parse_loopback_target("http://[::1]:3000/test").unwrap();
        assert_eq!(rewrite_loopback_url(&t5, 54321, true), "http://localhost:54321/test");

        let t6 = parse_loopback_target("http://app.localhost:3000/").unwrap();
        assert_eq!(rewrite_loopback_url(&t6, 54321, true), "http://app.localhost:54321/");

        assert_eq!(loopback_host("http://localhost:18051/").as_deref(), Some("localhost"));
        assert_eq!(loopback_host("http://127.0.0.1:18051/").as_deref(), Some("127.0.0.1"));
        assert_eq!(loopback_host("http://app.localhost:18051/").as_deref(), Some("app.localhost"));
        assert_eq!(loopback_host("https://example.com/"), None);

        assert_eq!(
            unrewrite_loopback_url("http://127.0.0.1:54321/dashboard?tab=1", 54321, 18051, Some("localhost")),
            "http://localhost:18051/dashboard?tab=1"
        );
        assert_eq!(
            unrewrite_loopback_url("http://app.localhost:54321/x", 54321, 18051, Some("localhost")),
            "http://app.localhost:18051/x"
        );
        assert_eq!(
            unrewrite_loopback_url("http://localhost:9999/other", 54321, 18051, Some("localhost")),
            "http://localhost:9999/other"
        );
        assert_eq!(
            unrewrite_loopback_url("https://example.com/login", 54321, 18051, Some("localhost")),
            "https://example.com/login"
        );
    }

    #[tokio::test]
    async fn local_forward_prefers_same_port_and_falls_back_when_busy() {
        // Reserve a free ephemeral port, then release it so we know a free port number.
        let probe = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let preferred = probe.local_addr().unwrap().port();
        drop(probe);

        let (v4, v6, bound_port) = bind_local_forward_listeners(preferred).await.unwrap();
        assert_eq!(bound_port, preferred);

        // While `preferred` is occupied, binding again must cleanly fall back to a different port.
        let (v4_b, _v6_b, fallback_port) = bind_local_forward_listeners(preferred).await.unwrap();
        assert_ne!(fallback_port, preferred);
        assert!(fallback_port > 0);
        drop((v4, v6, v4_b));
    }

    #[tokio::test]
    async fn tcp_tunnel_forwards_concurrent_streams_end_to_end() {
        // Simulated remote dev server echoing "ECHO:" + request bytes until EOF.
        let target_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let target_port = target_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = target_listener.accept().await {
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    let _ = sock.read_to_end(&mut req).await;
                    let mut resp = b"ECHO:".to_vec();
                    resp.extend_from_slice(&req);
                    let _ = sock.write_all(&resp).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        // Simulated remote browser_host WebSocket endpoint.
        let ws_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let ws_port = ws_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((sock, _)) = ws_listener.accept().await
                && let Ok(ws) = tokio_tungstenite::accept_async(sock).await
            {
                serve(ws).await;
            }
        });

        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{ws_port}"))
            .await
            .unwrap();
        let link = start_tunnel_link(Box::new(ws), target_port).await.unwrap();

        // Local forwarded listener feeding into `link`.
        let local_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let local_port = local_listener.local_addr().unwrap().port();
        let link_for_accept = link.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = local_listener.accept().await {
                let link = link_for_accept.clone();
                tokio::spawn(async move {
                    let stream_id = link.next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let (tx, rx) = mpsc::channel(64);
                    link.streams.lock().unwrap().insert(stream_id, tx);
                    let _ = link
                        .out_tx
                        .send(Message::Binary(encode_tunnel_frame(stream_id, TUNNEL_FRAME_OPEN, &[]).into()))
                        .await;
                    pump_tcp_stream(stream_id, tcp, rx, link.out_tx.clone(), link.streams.clone()).await;
                });
            }
        });

        // Run 4 concurrent streams through the single multiplexed tunnel.
        let mut handles = Vec::new();
        for i in 0..4u32 {
            handles.push(tokio::spawn(async move {
                let mut client = TcpStream::connect(("127.0.0.1", local_port)).await.unwrap();
                let payload = format!("hello-stream-{i}");
                client.write_all(payload.as_bytes()).await.unwrap();
                client.shutdown().await.unwrap();
                let mut reply = String::new();
                client.read_to_string(&mut reply).await.unwrap();
                assert_eq!(reply, format!("ECHO:{payload}"));
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
    }
}
