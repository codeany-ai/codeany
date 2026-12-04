//! Remote browser host: runs a persistent headless Chromium instance on this
//! machine (macOS, Windows, or headless Linux VPS) and streams interactive CDP
//! screencast frames + input events over WebSocket so another device's CodeAny
//! Browser panel can view and control this machine's browser directly.
//!
//! Wire protocol (one WebSocket connection = one Chromium tab):
//! - Client → Host (JSON text):
//!   - `{"op":"open","width":900,"height":640,"dpr":2.0,"url":"https://..."}` (first message)
//!   - `{"op":"navigate","url":"..."}`
//!   - `{"op":"back"}` | `{"op":"forward"}` | `{"op":"reload"}`
//!   - `{"op":"resize","width":...,"height":...,"dpr":...}`
//!   - `{"op":"mouse","kind":"move"|"down"|"up","x":...,"y":...,"button":"left"|"right"|"middle","clicks":1,"modifiers":0}`
//!   - `{"op":"wheel","x":...,"y":...,"dx":...,"dy":...,"modifiers":0}`
//!   - `{"op":"key","kind":"down"|"up","key":"Enter","code":"Enter","text":"","key_code":13,"modifiers":0}`
//!   - `{"op":"text","text":"..."}`
//!   - `{"op":"ports"}`
//! - Host → Client:
//!   - Binary frame: raw JPEG bytes of a `Page.screencastFrame`
//!   - JSON text:
//!     - `{"event":"ready","url":"...","title":"...","ports":[...]}`
//!     - `{"event":"navigated","url":"...","title":"...","can_back":bool,"can_forward":bool}`
//!     - `{"event":"ports","ports":[...]}`
//!     - `{"event":"error","message":"..."}`

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use futures::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    sync::Mutex,
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

/// The service another device asks for over peer/relay/SSH.
pub const SERVICE: &str = "codeany.browser";

/// Dev-server ports surfaced on the remote Browser start page.
const DEV_PORTS: &[u16] = &[3000, 3001, 4000, 4200, 4321, 5000, 5173, 5174, 8000, 8080, 8787, 8888];

static URL: Mutex<Option<String>> = Mutex::const_new(None);
static CHROMIUM: Mutex<Option<ChromiumDaemon>> = Mutex::const_new(None);

struct ChromiumDaemon {
    port: u16,
    child: Child,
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
    if req["op"].as_str() != Some("open") {
        let _ = send_json(&mut ws, json!({ "event": "error", "message": "expected open request" })).await;
        return;
    }

    let width = req["width"].as_u64().unwrap_or(960).clamp(240, 2560) as u32;
    let height = req["height"].as_u64().unwrap_or(720).clamp(200, 2000) as u32;
    let dpr = req["dpr"].as_f64().unwrap_or(1.0).clamp(1.0, 2.0);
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

    let (target_id, cdp_url) = match create_page_target(port).await {
        Ok(target) => target,
        Err(err) => {
            let _ = send_json(&mut ws, json!({ "event": "error", "message": format!("{err:#}") })).await;
            return;
        }
    };

    let run_result = run_cdp_session(&mut ws, &cdp_url, width, height, dpr, initial_url, ports).await;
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

async fn run_cdp_session(
    client_ws: &mut WebSocketStream<TcpStream>,
    cdp_url: &str,
    mut width: u32,
    mut height: u32,
    mut dpr: f64,
    initial_url: Option<String>,
    ports: Vec<u16>,
) -> Result<()> {
    let (cdp_ws, _) = tokio_tungstenite::connect_async(cdp_url)
        .await
        .context("failed to attach to Chromium CDP page")?;
    let (mut cdp_tx, mut cdp_rx) = cdp_ws.split();

    let mut next_id: u64 = 1;
    let mut pending_nav_action: HashMap<u64, i64> = HashMap::new(); // id -> delta (-1 back, +1 forward, 0 state sync)

    send_cdp(&mut cdp_tx, &mut next_id, "Page.enable", json!({})).await?;
    send_cdp(&mut cdp_tx, &mut next_id, "Runtime.enable", json!({})).await?;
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
            client_msg = client_ws.next() => {
                let Some(Ok(msg)) = client_msg else { break };
                let Message::Text(text) = msg else { continue };
                let Ok(cmd) = serde_json::from_str::<Value>(&text) else { continue };
                match cmd["op"].as_str().unwrap_or("") {
                    "navigate" => {
                        if let Some(url) = cmd["url"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                            let _ = send_cdp(&mut cdp_tx, &mut next_id, "Page.navigate", json!({ "url": url })).await;
                        }
                    }
                    "back" => {
                        if let Ok(id) = send_cdp(&mut cdp_tx, &mut next_id, "Page.getNavigationHistory", json!({})).await {
                            pending_nav_action.insert(id, -1);
                        }
                    }
                    "forward" => {
                        if let Ok(id) = send_cdp(&mut cdp_tx, &mut next_id, "Page.getNavigationHistory", json!({})).await {
                            pending_nav_action.insert(id, 1);
                        }
                    }
                    "reload" => {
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
                            let _ = apply_viewport(&mut cdp_tx, &mut next_id, width, height, dpr).await;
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

                // Handle responses to our own CDP requests (like Page.getNavigationHistory).
                if let Some(id) = val["id"].as_u64() {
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
        }),
    )
    .await?;
    let max_w = ((width as f64) * dpr).round().min(2560.0) as u32;
    let max_h = ((height as f64) * dpr).round().min(2000.0) as u32;
    send_cdp(
        cdp_tx,
        next_id,
        "Page.startScreencast",
        json!({
            "format": "jpeg",
            "quality": 75,
            "maxWidth": max_w,
            "maxHeight": max_h,
            "everyNthFrame": 1,
        }),
    )
    .await?;
    Ok(())
}

async fn ensure_chromium() -> Result<u16> {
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
        "--disable-dev-shm-usage",
        "--disable-gpu",
        "--hide-scrollbars",
        "--mute-audio",
        "--window-size=1280,800",
    ])
    .arg(format!("--user-data-dir={}", profile.display()))
    .arg("about:blank")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());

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

    *guard = Some(ChromiumDaemon { port, child });
    Ok(port)
}

fn parse_devtools_port(line: &str) -> Option<u16> {
    let idx = line.find("ws://127.0.0.1:")?;
    let rest = &line[idx + "ws://127.0.0.1:".len()..];
    let port_str = rest.split('/').next()?;
    port_str.parse().ok()
}

async fn cdp_alive(port: u16) -> bool {
    let Ok(client) = reqwest::Client::builder().timeout(Duration::from_secs(2)).build() else {
        return false;
    };
    client
        .get(format!("http://127.0.0.1:{port}/json/version"))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

async fn create_page_target(port: u16) -> Result<(String, String)> {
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

async fn close_page_target(port: u16, target_id: &str) {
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

#[cfg(test)]
mod tests {
    use super::{parse_devtools_port, parse_ss_ports};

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
}
