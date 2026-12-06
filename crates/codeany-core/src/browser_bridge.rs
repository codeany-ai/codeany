//! CodeAny Browser Extension Native Messaging bridge (`ai.codeany.browser`).
//!
//! Architecture:
//! 1. `codeany-core` binds a local authenticated loopback TCP listener and
//!    writes `{port, token}` to `~/.codeany/browser-bridge.json` (`0600`).
//! 2. Chrome/Edge/Brave/Arc/Chromium launches `~/.codeany/bin/codeany-browser-host`
//!    (which execs `codeany __browser-host`) via the Native Messaging Host
//!    manifest (`ai.codeany.browser` or `ai.codeany.browser.dev` in debug).
//! 3. `run_native_host()` relays Chrome Native Messaging 4-byte LE length-prefixed
//!    JSON frames over stdin/stdout <-> authenticated NDJSON lines to `codeany-core`.
//! 4. `codeany-core` tracks the active extension connection, sends `welcome`
//!    (with `blocked_origins`), dispatches `call` requests, handles `stopped`
//!    signals from the browser Stop button, and registers a host `ToolProvider`
//!    on `agl` so embedded `agl` consumers can invoke `browser_*` too.

use std::{
    collections::{HashMap, HashSet},
    io::{BufRead as _, Write as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpListener, TcpStream},
    sync::{Mutex, mpsc, oneshot},
};

pub const PROTOCOL: u32 = 1;
pub const NATIVE_HOST_ARG: &str = "__browser-host";
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

/// Default Chrome/Chromium extension IDs allowed to talk to the native host.
/// Users loading an unpacked extension can add their local ID via
/// `codeany browser install-host --extension-id <id>` or `CODEANY_EXTENSION_ID`.
pub const DEFAULT_EXTENSION_ORIGINS: &[&str] = &[
    // Deterministic CodeAny Browser Extension dev ID (from extensions/codeany-browser/keys/dev-public.pem).
    "chrome-extension://ldnlfcfanbbbcimlnmhfgjjfpmbgojpj/",
];

pub fn host_name() -> &'static str {
    if cfg!(debug_assertions) {
        "ai.codeany.browser.dev"
    } else {
        "ai.codeany.browser"
    }
}

pub fn bridge_file() -> PathBuf {
    crate::paths::home().join("browser-bridge.json")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BridgeEndpoint {
    port: u16,
    token: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ExtensionInfo {
    pub browser: String,
    pub extension_version: String,
    pub protocol: u32,
    pub connected_at_ms: u64,
}

struct ActiveConnection {
    id: u64,
    info: ExtensionInfo,
    tx: mpsc::UnboundedSender<String>,
}

struct BridgeState {
    next_conn_id: u64,
    active: Option<ActiveConnection>,
    pending: HashMap<String, oneshot::Sender<Result<Value, ExtensionError>>>,
    stopped_sessions: HashSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExtensionError {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub state: Option<Value>,
}

impl std::fmt::Display for ExtensionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ExtensionError {}

static STATE: OnceLock<Arc<Mutex<BridgeState>>> = OnceLock::new();
static STARTED: OnceLock<()> = OnceLock::new();
static EXTRA_EXT_IDS: StdMutex<Vec<String>> = StdMutex::new(Vec::new());

fn state() -> &'static Arc<Mutex<BridgeState>> {
    STATE.get_or_init(|| {
        Arc::new(Mutex::new(BridgeState {
            next_conn_id: 1,
            active: None,
            pending: HashMap::new(),
            stopped_sessions: HashSet::new(),
        }))
    })
}

/// Start the local browser-extension bridge listener on `agl_bridge::runtime()`
/// and ensure the Native Messaging host manifest is registered for installed
/// Chromium-family browsers.
pub fn start() {
    if STARTED.set(()).is_err() {
        return;
    }
    if !crate::is_server_mode() {
        let _ = install_manifests(&[]);
    }
    let st = state().clone();
    crate::agl_bridge::runtime().spawn(async move {
        if let Err(err) = serve_bridge(st).await {
            eprintln!("codeany: browser bridge failed: {err:#}");
        }
    });
}

async fn serve_bridge(st: Arc<Mutex<BridgeState>>) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let token = uuid::Uuid::new_v4().simple().to_string();
    let endpoint = BridgeEndpoint { port, token: token.clone() };
    agl::config::write_private(&bridge_file(), &serde_json::to_vec(&endpoint)?)?;
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(a) => a,
            Err(err) => {
                eprintln!("codeany: browser bridge accept error: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let st = st.clone();
        let token = token.clone();
        tokio::spawn(async move {
            let _ = handle_host_connection(stream, st, token).await;
        });
    }
}

async fn handle_host_connection(
    stream: TcpStream,
    st: Arc<Mutex<BridgeState>>,
    expected_token: String,
) -> Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut auth_line = String::new();
    if reader.read_line(&mut auth_line).await? == 0 {
        return Ok(());
    }
    let auth: Value = serde_json::from_str(auth_line.trim())?;
    if auth["token"].as_str() != Some(expected_token.as_str()) {
        bail!("invalid browser bridge token");
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(mut line) = rx.recv().await {
            line.push('\n');
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if write_half.flush().await.is_err() {
                break;
            }
        }
    });

    let mut conn_id: Option<u64> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        match msg["type"].as_str() {
            Some("hello") => {
                let protocol = msg["protocol"].as_u64().unwrap_or(0) as u32;
                let browser = msg["browser"].as_str().unwrap_or("chrome").to_string();
                let extension_version = msg["extension_version"].as_str().unwrap_or("0.0.0").to_string();
                let blocked_origins = crate::automation::policy().blocked_sites;
                let welcome = json!({
                    "type": "welcome",
                    "protocol": PROTOCOL,
                    "blocked_origins": blocked_origins,
                });
                let _ = tx.send(welcome.to_string());
                if protocol != PROTOCOL {
                    break;
                }
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                let mut g = st.lock().await;
                let id = g.next_conn_id;
                g.next_conn_id += 1;
                conn_id = Some(id);
                g.active = Some(ActiveConnection {
                    id,
                    info: ExtensionInfo {
                        browser,
                        extension_version,
                        protocol,
                        connected_at_ms: now,
                    },
                    tx: tx.clone(),
                });
            }
            Some("result") => {
                let Some(id) = msg["id"].as_str() else { continue };
                let sender = st.lock().await.pending.remove(id);
                if let Some(reply) = sender {
                    if let Some(err_val) = msg.get("error").filter(|v| !v.is_null()) {
                        let parsed: ExtensionError = serde_json::from_value(err_val.clone()).unwrap_or(
                            ExtensionError {
                                code: "failed".into(),
                                message: err_val.to_string(),
                                origin: None,
                                state: None,
                            },
                        );
                        let _ = reply.send(Err(parsed));
                    } else {
                        let _ = reply.send(Ok(msg["result"].clone()));
                    }
                }
            }
            Some("stopped") => {
                if let Some(session) = msg["session"].as_str() {
                    st.lock().await.stopped_sessions.insert(session.to_string());
                }
            }
            _ => {}
        }
    }

    if let Some(id) = conn_id {
        let mut g = st.lock().await;
        if g.active.as_ref().is_some_and(|a| a.id == id) {
            g.active = None;
            let pending = std::mem::take(&mut g.pending);
            for (_, tx) in pending {
                let _ = tx.send(Err(ExtensionError {
                    code: "failed".into(),
                    message: "browser extension disconnected".into(),
                    origin: None,
                    state: None,
                }));
            }
        }
    }
    writer.abort();
    Ok(())
}

pub async fn extension_info() -> Option<ExtensionInfo> {
    state().lock().await.active.as_ref().map(|a| a.info.clone())
}

pub async fn is_connected() -> bool {
    state().lock().await.active.is_some()
}

pub async fn is_session_stopped(session: &str) -> bool {
    state().lock().await.stopped_sessions.contains(session)
}

pub async fn reset_session(session: &str) {
    let tx = {
        let mut g = state().lock().await;
        g.stopped_sessions.remove(session);
        g.active.as_ref().map(|a| a.tx.clone())
    };
    if let Some(tx) = tx {
        let _ = tx.send(json!({ "type": "reset", "session": session }).to_string());
    }
}

pub async fn stop_session(session: &str) {
    state().lock().await.stopped_sessions.insert(session.to_string());
}

/// Send one `browser_*` tool call to the connected Chrome extension.
pub async fn call_extension(
    tool: &str,
    mut args: Value,
    session: &str,
    allowed_sites: &[String],
) -> Result<Value, ExtensionError> {
    let call_id = uuid::Uuid::new_v4().simple().to_string();
    let (reply_tx, reply_rx) = oneshot::channel();
    let tx = {
        let mut g = state().lock().await;
        if g.stopped_sessions.contains(session) {
            return Err(ExtensionError {
                code: "stopped_by_user".into(),
                message: "the person stopped the browser in this conversation; wait for them".into(),
                origin: None,
                state: None,
            });
        }
        let Some(tx) = g.active.as_ref().map(|a| a.tx.clone()) else {
            return Err(ExtensionError {
                code: "not_connected".into(),
                message: "CodeAny Browser Extension is not connected".into(),
                origin: None,
                state: None,
            });
        };
        g.pending.insert(call_id.clone(), reply_tx);
        tx
    };

    if !args.is_object() {
        args = json!({});
    }
    if let Some(obj) = args.as_object_mut() {
        obj.insert("_sites".into(), json!(allowed_sites));
    }

    let payload = json!({
        "type": "call",
        "id": call_id,
        "tool": tool,
        "args": args,
        "session": session,
    });
    if tx.send(payload.to_string()).is_err() {
        state().lock().await.pending.remove(&call_id);
        return Err(ExtensionError {
            code: "not_connected".into(),
            message: "browser extension connection closed".into(),
            origin: None,
            state: None,
        });
    }

    match tokio::time::timeout(CALL_TIMEOUT, reply_rx).await {
        Ok(Ok(res)) => res,
        Ok(Err(_)) => Err(ExtensionError {
            code: "failed".into(),
            message: "browser extension dropped the request".into(),
            origin: None,
            state: None,
        }),
        Err(_) => {
            state().lock().await.pending.remove(&call_id);
            Err(ExtensionError {
                code: "timeout".into(),
                message: "browser extension call timed out".into(),
                origin: None,
                state: None,
            })
        }
    }
}

// ---- Native Messaging Host (`codeany __browser-host`) ----------------------

/// Entry point for Chrome Native Messaging (`codeany __browser-host`).
/// Bridges 4-byte LE length-prefixed stdin/stdout JSON frames with
/// `codeany-core`'s local authenticated bridge listener.
pub fn run_native_host() -> i32 {
    match native_host_main() {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany-browser-host: {err:#}");
            1
        }
    }
}

fn native_host_main() -> Result<()> {
    let endpoint: BridgeEndpoint = serde_json::from_slice(
        &std::fs::read(bridge_file()).context("CodeAny core is not running (missing browser-bridge.json)")?,
    )?;
    let stream = std::net::TcpStream::connect(("127.0.0.1", endpoint.port))
        .context("failed to connect to CodeAny core browser bridge")?;
    let mut tcp_write = stream.try_clone()?;
    let tcp_read = stream;

    // Authenticate with the bridge first.
    let auth = format!("{}\n", json!({ "token": endpoint.token }));
    tcp_write.write_all(auth.as_bytes())?;
    tcp_write.flush()?;

    // Thread 1: read NDJSON lines from CodeAny core -> write 4-byte LE frames to stdout.
    // When CodeAny core restarts or closes the TCP bridge, exit immediately so
    // Chrome observes `port.onDisconnect` and reconnects to the new bridge instead
    // of leaving the main thread blocked forever on stdin.
    let out_thread = std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(tcp_read);
        let mut stdout = std::io::stdout().lock();
        let mut line = String::new();
        loop {
            line.clear();
            let Ok(n) = reader.read_line(&mut line) else {
                break;
            };
            if n == 0 {
                break;
            }
            let payload = line.trim();
            if payload.is_empty() {
                continue;
            }
            if write_nm_frame(&mut stdout, payload.as_bytes()).is_err() {
                break;
            }
        }
        std::process::exit(0);
    });

    // Main thread: read 4-byte LE frames from stdin -> write NDJSON lines to CodeAny core.
    let mut stdin = std::io::stdin().lock();
    while let Some(frame) = read_nm_frame(&mut stdin)? {
        // Normalize newlines so each message is a single NDJSON line.
        let val: Value = serde_json::from_slice(&frame).context("invalid JSON from extension")?;
        let mut line = serde_json::to_vec(&val)?;
        line.push(b'\n');
        tcp_write.write_all(&line)?;
        tcp_write.flush()?;
    }

    let _ = tcp_write.shutdown(std::net::Shutdown::Both);
    let _ = out_thread.join();
    Ok(())
}

pub fn read_nm_frame(r: &mut impl std::io::Read) -> Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        bail!("native messaging frame length out of bounds: {len}");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

pub fn write_nm_frame(w: &mut impl std::io::Write, payload: &[u8]) -> Result<()> {
    let len = u32::try_from(payload.len()).context("frame too large")?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()?;
    Ok(())
}

// ---- Native Messaging Manifest Installer -----------------------------------

fn launcher_script_path() -> PathBuf {
    let bin = crate::paths::home().join("bin");
    if cfg!(windows) {
        bin.join("codeany-browser-host.cmd")
    } else {
        bin.join("codeany-browser-host")
    }
}

fn ensure_launcher_script() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot determine codeany executable path")?;
    let path = launcher_script_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let home = crate::paths::home();
    #[cfg(windows)]
    let script = format!(
        "@echo off\r\nset CODEANY_HOME={}\r\n\"{}\" {} %*\r\n",
        home.display(),
        exe.display(),
        NATIVE_HOST_ARG
    );
    #[cfg(not(windows))]
    let script = format!(
        "#!/bin/sh\nexport CODEANY_HOME='{}'\nexec '{}' {} \"$@\"\n",
        home.display().to_string().replace('\'', r"'\''"),
        exe.display().to_string().replace('\'', r"'\''"),
        NATIVE_HOST_ARG
    );
    std::fs::write(&path, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
    }
    Ok(path)
}

fn chromium_manifest_dirs() -> Vec<(&'static str, PathBuf)> {
    let home = crate::paths::user_home();
    #[cfg(target_os = "macos")]
    {
        let support = home.join("Library/Application Support");
        vec![
            ("chrome", support.join("Google/Chrome/NativeMessagingHosts")),
            ("edge", support.join("Microsoft Edge/NativeMessagingHosts")),
            ("brave", support.join("BraveSoftware/Brave-Browser/NativeMessagingHosts")),
            ("arc", support.join("Arc/User Data/NativeMessagingHosts")),
            ("chromium", support.join("Chromium/NativeMessagingHosts")),
        ]
    }
    #[cfg(target_os = "linux")]
    {
        let config = home.join(".config");
        vec![
            ("chrome", config.join("google-chrome/NativeMessagingHosts")),
            ("chromium", config.join("chromium/NativeMessagingHosts")),
            ("brave", config.join("BraveSoftware/Brave-Browser/NativeMessagingHosts")),
            ("edge", config.join("microsoft-edge/NativeMessagingHosts")),
        ]
    }
    #[cfg(target_os = "windows")]
    {
        vec![("codeany", crate::paths::home().join("native-messaging"))]
    }
}

/// Whether the Native Messaging host manifest is currently registered in at
/// least one browser profile directory on this machine.
pub fn native_host_registered() -> bool {
    let name = host_name();
    chromium_manifest_dirs()
        .into_iter()
        .any(|(_, dir)| dir.join(format!("{name}.json")).is_file())
}

/// Install Native Messaging Host manifests for Chromium-based browsers so the
/// CodeAny Browser Extension can connect automatically.
pub fn install_manifests(extra_extension_ids: &[String]) -> Result<Value> {
    if !extra_extension_ids.is_empty() {
        let mut stored = EXTRA_EXT_IDS.lock().unwrap();
        for id in extra_extension_ids {
            let trimmed = id.trim();
            if !trimmed.is_empty() && !stored.iter().any(|s| s == trimmed) {
                stored.push(trimmed.to_string());
            }
        }
    }

    let launcher = ensure_launcher_script()?;
    let mut origins: Vec<String> = DEFAULT_EXTENSION_ORIGINS.iter().map(|s| s.to_string()).collect();
    if let Ok(env_ids) = std::env::var("CODEANY_EXTENSION_ID") {
        for id in env_ids.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let origin = format_chrome_origin(id);
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
    }
    for id in EXTRA_EXT_IDS.lock().unwrap().iter() {
        let origin = format_chrome_origin(id);
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    // Preserve any user-added origins already written in an existing Chrome manifest.
    let name = host_name();
    for (_, dir) in chromium_manifest_dirs() {
        let existing = dir.join(format!("{name}.json"));
        if let Ok(bytes) = std::fs::read(&existing)
            && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
            && let Some(arr) = val["allowed_origins"].as_array()
        {
            for item in arr.iter().filter_map(Value::as_str) {
                if item.starts_with("chrome-extension://") && !origins.iter().any(|o| o == item) {
                    origins.push(item.to_string());
                }
            }
        }
    }

    let manifest = json!({
        "name": name,
        "description": "CodeAny Browser Extension Native Messaging Host",
        "path": launcher.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": origins,
    });
    let body = serde_json::to_vec_pretty(&manifest)?;

    let mut installed = Vec::new();
    for (browser, dir) in chromium_manifest_dirs() {
        // Write into browser dirs whose parent app-support dir exists, or Chrome's dir.
        let parent_exists = dir.parent().is_some_and(Path::exists);
        if !parent_exists && browser != "chrome" {
            continue;
        }
        if std::fs::create_dir_all(&dir).is_ok() {
            let file = dir.join(format!("{name}.json"));
            if std::fs::write(&file, &body).is_ok() {
                installed.push(json!({
                    "browser": browser,
                    "manifest": file.to_string_lossy(),
                }));
            }
        }
    }

    Ok(json!({
        "ok": true,
        "host_name": name,
        "launcher": launcher.to_string_lossy(),
        "allowed_origins": origins,
        "installed": installed,
    }))
}

fn format_chrome_origin(id_or_origin: &str) -> String {
    let trimmed = id_or_origin.trim();
    if trimmed.starts_with("chrome-extension://") {
        if trimmed.ends_with('/') {
            trimmed.to_string()
        } else {
            format!("{trimmed}/")
        }
    } else {
        format!("chrome-extension://{trimmed}/")
    }
}

/// Register CodeAny's `browser_*` tools onto `agl`'s host `ToolProvider` registry
/// so any `agl` consumer can discover and invoke them.
pub fn register_agl_provider() {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    if REGISTERED.set(()).is_err() {
        return;
    }
    let _ = agl::machine::provider::register_provider(Arc::new(AglBrowserProvider));
}

struct AglBrowserProvider;

impl agl::machine::provider::ToolProvider for AglBrowserProvider {
    fn tools(&self) -> Vec<agl::machine::provider::ToolDef> {
        let tab_id = json!({ "type": "integer", "description": "Tab id from browser_tabs or browser_open." });
        vec![
            agl::machine::provider::ToolDef {
                name: "browser_tabs".into(),
                description: "List open tabs managed by CodeAny Browser Use.".into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
            agl::machine::provider::ToolDef {
                name: "browser_open".into(),
                description: "Open a URL in a new browser tab and return its numbered accessibility snapshot.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["url"],
                    "properties": { "url": { "type": "string" } }
                }),
            },
            agl::machine::provider::ToolDef {
                name: "browser_snapshot".into(),
                description: "Read the numbered element snapshot (and optional screenshot) of a browser tab.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["tab_id"],
                    "properties": { "tab_id": tab_id, "screenshot": { "type": "boolean" } }
                }),
            },
            agl::machine::provider::ToolDef {
                name: "browser_click".into(),
                description: "Click an element by [n] number or x/y coordinates in a browser tab.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["tab_id"],
                    "properties": { "tab_id": tab_id, "element": { "type": "integer" }, "x": { "type": "number" }, "y": { "type": "number" } }
                }),
            },
            agl::machine::provider::ToolDef {
                name: "browser_type".into(),
                description: "Type text into a browser tab or element [n].".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["tab_id", "text"],
                    "properties": { "tab_id": tab_id, "element": { "type": "integer" }, "text": { "type": "string" }, "submit": { "type": "boolean" } }
                }),
            },
            agl::machine::provider::ToolDef {
                name: "browser_screenshot".into(),
                description: "Capture a screenshot of a browser tab.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["tab_id"],
                    "properties": { "tab_id": tab_id }
                }),
            },
            agl::machine::provider::ToolDef {
                name: "browser_close".into(),
                description: "Close a browser tab.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["tab_id"],
                    "properties": { "tab_id": tab_id }
                }),
            },
        ]
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        ctx: agl::machine::provider::CallContext,
    ) -> agl::machine::provider::BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            crate::browser_use::call(name, args, "auto", &ctx.session, ctx.images).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_messaging_frame_roundtrips() {
        let payload = br#"{"type":"hello","protocol":1}"#;
        let mut buf = Vec::new();
        write_nm_frame(&mut buf, payload).unwrap();
        assert_eq!(&buf[..4], &(payload.len() as u32).to_le_bytes());
        let mut cursor = std::io::Cursor::new(buf);
        let decoded = read_nm_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded, payload);
        assert!(read_nm_frame(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn formats_chrome_extension_origins() {
        assert_eq!(format_chrome_origin("abcdef"), "chrome-extension://abcdef/");
        assert_eq!(format_chrome_origin("chrome-extension://abcdef"), "chrome-extension://abcdef/");
        assert_eq!(format_chrome_origin("chrome-extension://abcdef/"), "chrome-extension://abcdef/");
    }

    #[tokio::test]
    async fn bridge_handles_hello_call_and_result_over_loopback() {
        let st = Arc::new(Mutex::new(BridgeState {
            next_conn_id: 1,
            active: None,
            pending: HashMap::new(),
            stopped_sessions: HashSet::new(),
        }));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "test-token".to_string();

        let st_srv = st.clone();
        let tok_srv = token.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = handle_host_connection(stream, st_srv, tok_srv).await;
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let (r, mut w) = client.split();
        let mut reader = BufReader::new(r);
        w.write_all(format!("{}\n", json!({ "token": token })).as_bytes()).await.unwrap();
        w.write_all(
            format!(
                "{}\n",
                json!({ "type": "hello", "protocol": PROTOCOL, "extension_version": "0.1.0", "browser": "chrome" })
            )
            .as_bytes(),
        )
        .await
        .unwrap();

        let mut welcome_line = String::new();
        reader.read_line(&mut welcome_line).await.unwrap();
        let welcome: Value = serde_json::from_str(welcome_line.trim()).unwrap();
        assert_eq!(welcome["type"], "welcome");
        assert_eq!(welcome["protocol"], PROTOCOL);

        // Wait briefly for server to register active connection.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let info = st.lock().await.active.as_ref().map(|a| a.info.clone()).unwrap();
        assert_eq!(info.browser, "chrome");
        assert_eq!(info.extension_version, "0.1.0");

        // Simulate a tool call dispatched over the active connection.
        let (reply_tx, reply_rx) = oneshot::channel();
        let call_id = "call-1".to_string();
        let tx = {
            let mut g = st.lock().await;
            g.pending.insert(call_id.clone(), reply_tx);
            g.active.as_ref().unwrap().tx.clone()
        };
        tx.send(json!({ "type": "call", "id": call_id, "tool": "browser_tabs", "args": {}, "session": "s1" }).to_string())
            .unwrap();

        let mut call_line = String::new();
        reader.read_line(&mut call_line).await.unwrap();
        let call_msg: Value = serde_json::from_str(call_line.trim()).unwrap();
        assert_eq!(call_msg["type"], "call");
        assert_eq!(call_msg["tool"], "browser_tabs");

        w.write_all(
            format!("{}\n", json!({ "type": "result", "id": "call-1", "result": { "tabs": [] } })).as_bytes(),
        )
        .await
        .unwrap();

        let res = reply_rx.await.unwrap().unwrap();
        assert_eq!(res["tabs"], json!([]));

        let _ = w.shutdown().await;
        drop(reader);
        drop(client);
        let _ = server.await;
    }
}
