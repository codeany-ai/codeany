//! Other devices, from an agent's shell.
//!
//! The agents run commands, so the way to reach the devices connected in
//! Settings → Devices is a command: `codeany devices`, `codeany send` and
//! `codeany fetch`. The command is this binary; it asks the running app,
//! over a local socket (`cli.json` in CodeAny's home holds its port and a
//! token), and the app does the work over the link it already keeps with
//! each device, so the agent never holds a key.
//!
//! Moving a file follows the thread's access, as chosen under the input:
//! Full access and Auto edit move it, Ask first asks (once, or for the rest
//! of the thread), Read only refuses. Each new session of a thread on this
//! machine is told about the command (`briefing`).

use std::{
    io::{BufRead as _, BufReader, Write as _},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use futures::{
    StreamExt as _,
    channel::{mpsc, oneshot},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

use crate::{
    agl_bridge,
    remote,
};

/// The most a file may weigh: what agl moves in one call.
const MAX_BYTES: u64 = 100 * 1024 * 1024;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// What the command sends the app: one JSON line.
#[derive(Debug, Serialize, Deserialize)]
struct Request {
    token: String,
    #[serde(default)]
    thread: Option<u64>,
    #[serde(flatten)]
    command: Command,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Devices,
    /// Another start of the app: show a window (see [`open_running`]).
    Window,
    CloseWindow,
    Desktop { method: String, params: Value },
    Shutdown,
    Authorize { device: String, action: Box<Command> },
    ApproveAutomation { kind: String, target: String, label: String, tool: String },
    /// Ask the device whose authorization code this is to connect.
    Pair { code: String },
    /// Whether the device asked accepted; this one shares itself once it has.
    PairCheck { public_key: String },
    /// An authorization code for another device to connect with.
    Invite,
    /// The devices asking to connect, and accepting one.
    Requests,
    Accept { query: String },
    /// A request to a device's `codeany` service (`None`: this one's),
    /// answered with its JSON result. What `codeany threads|run|…` use.
    Call {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        method: String,
        #[serde(default)]
        params: Value,
    },
    /// `local` is absolute; `remote` is absolute or starts with `~/`.
    Send { device: String, local: PathBuf, remote: String },
    Fetch { device: String, remote: String, local: PathBuf },
}

#[derive(Debug, Serialize, Deserialize)]
struct Reply {
    ok: bool,
    text: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Socket {
    port: u16,
    token: String,
}

fn socket_file() -> PathBuf {
    crate::paths::home().join("cli.json")
}

// ---- The command ---------------------------------------------------------

/// The subcommands this binary takes before it is an app.
pub fn is_command(arg: &str) -> bool {
    matches!(arg, "devices" | "send" | "fetch" | "pair" | "invite" | "requests" | "accept")
}

const USAGE: &str = "usage:
  codeany devices
  codeany send <device> <file> [destination, default ~/Downloads/]
  codeany fetch <device> <path on the device> [local destination, default .]
  codeany pair <authorization code>   connect this machine to a device (the code is in its Settings → Devices)
  codeany invite                      an authorization code for another machine to connect here
  codeany requests                    the devices asking to connect; codeany accept <name or code>
options: --thread <id> (or CODEANY_THREAD), the thread asking";

/// Run `codeany devices|send|fetch …`; the exit code.
pub fn run_cli(args: &[String]) -> i32 {
    match cli(args) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(err) => {
            eprintln!("codeany: {err:#}");
            1
        }
    }
}

fn cli(args: &[String]) -> Result<String> {
    let mut thread = std::env::var("CODEANY_THREAD").ok().and_then(|v| v.parse().ok());
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--thread" {
            thread = Some(it.next().and_then(|v| v.parse().ok()).ok_or_else(|| anyhow!("--thread takes a number"))?);
        } else if let Some(v) = arg.strip_prefix("--thread=") {
            thread = Some(v.parse().map_err(|_| anyhow!("--thread takes a number"))?);
        } else if arg == "-h" || arg == "--help" {
            return Ok(USAGE.into());
        } else {
            rest.push(arg.as_str());
        }
    }
    let cwd = std::env::current_dir().context("no current folder")?;
    let command = match rest.as_slice() {
        ["devices"] => Command::Devices,
        ["pair", code] => return pair(code),
        ["invite"] => Command::Invite,
        ["requests"] => Command::Requests,
        ["accept", query] => Command::Accept { query: query.to_string() },
        ["send", device, file, dest @ ..] if dest.len() <= 1 => {
            let local = absolute(&cwd, file);
            let meta = std::fs::metadata(&local).with_context(|| format!("cannot read {}", local.display()))?;
            if !meta.is_file() {
                bail!("{} is not a file (send one file at a time; zip a folder first)", local.display());
            }
            if meta.len() > MAX_BYTES {
                bail!("{} is larger than 100 MB", local.display());
            }
            let name = file_name(&local)?;
            Command::Send { device: device.to_string(), remote: remote_destination(dest.first().copied(), &name)?, local }
        }
        ["fetch", device, path, dest @ ..] if dest.len() <= 1 => {
            let name = path.rsplit('/').next().filter(|n| !n.is_empty() && *n != "~").ok_or_else(|| anyhow!("{path} names no file"))?;
            let local = absolute(&cwd, dest.first().copied().unwrap_or("."));
            let local = if local.is_dir() || dest.first().is_some_and(|d| d.ends_with('/')) { local.join(name) } else { local };
            Command::Fetch { device: device.to_string(), remote: path.to_string(), local }
        }
        _ => bail!("{USAGE}"),
    };
    request(thread, command)
}

/// Send `command` to the CodeAny running here (the app, or `codeany
/// serve`); its answer.
fn request(thread: Option<u64>, command: Command) -> Result<String> {
    current_socket()?.request(thread, command)
}

fn current_socket() -> Result<Socket> {
    if crate::desktop_core::is_client() {
        // A restarted service publishes a new token. The desktop uses it
        // only after attach() has checked that service's build.
        return DESKTOP_ENDPOINT.lock().unwrap().clone()
            .context("Waiting for the CodeAny background service");
    }
    Socket::read(&socket_file())
}

fn request_window(thread: Option<u64>, command: Command) -> Result<String> {
    Socket::read_window(&window_file())?.request_with_not_running(thread, command, window_not_running)
}

fn not_running() -> anyhow::Error {
    anyhow!("CodeAny is not running here; open the app, or run `codeany serve`")
}

fn window_not_running() -> anyhow::Error {
    anyhow!("no CodeAny window is listening")
}

impl Socket {
    fn read(path: &Path) -> Result<Self> {
        Self::read_with(path, not_running)
    }

    fn read_window(path: &Path) -> Result<Self> {
        Self::read_with(path, window_not_running)
    }

    fn read_with(path: &Path, missing: fn() -> anyhow::Error) -> Result<Self> {
        std::fs::read(path).ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or_else(missing)
    }

    pub fn desktop_call(&self, method: &str, params: Value) -> Result<Value> {
        let reply = self.request(None, Command::Desktop { method: method.into(), params })?;
        Ok(serde_json::from_str(&reply)?)
    }

    pub(crate) fn stop_core(&self) -> Result<()> {
        self.stop_core_with_pid(None)
    }

    pub(crate) fn stop_core_with_pid(&self, pid: Option<u32>) -> Result<()> {
        let pid = pid.or_else(|| {
            self.request(
                None,
                Command::Desktop {
                    method: "hello".into(),
                    params: Value::Null,
                },
            )
            .ok()
            .and_then(|reply| serde_json::from_str::<Value>(&reply).ok())
            .and_then(|info| info["pid"].as_u64())
            .and_then(|p| u32::try_from(p).ok())
        }).or_else(|| crate::serve::recorded_owner().map(|(p, _)| p));

        let shutdown_sent = self.request(None, Command::Shutdown);
        if shutdown_sent.is_ok() {
            // Acknowledging the request precedes draining the SDK, flushing the DB,
            // and final process exit. Wait until the old process exits or a
            // replacement service takes over so launchd/systemd do not treat a
            // subsequent restart as a no-op while the previous process tears down.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut unlocked_at: Option<std::time::Instant> = None;
            loop {
                // A replacement service has already started and published its own socket.
                if Socket::read(&socket_file()).is_ok_and(|current| current != *self) {
                    return Ok(());
                }
                // The old PID has exited (even if launchd already restarted a replacement
                // that re-acquired engine.lock before publishing its new cli.json).
                if pid.is_some_and(|p| !pid_alive(p)) {
                    return Ok(());
                }
                if crate::serve::lock().is_ok() {
                    if pid.is_none_or(|pid| !pid_alive(pid)) {
                        return Ok(());
                    }
                    let since = *unlocked_at.get_or_insert_with(std::time::Instant::now);
                    // Guard against an unreaped zombie or PID reuse keeping kill(0) alive.
                    if since.elapsed() >= Duration::from_secs(3) {
                        return Ok(());
                    }
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        if let Some(pid) = pid {
            eprintln!(
                "codeany: background service pid {pid} did not stop cleanly; terminating it"
            );
            terminate_service_pid(pid, Some(self))?;
            return Ok(());
        }
        shutdown_sent?;
        bail!("CodeAny has not finished shutting down")
    }

    fn request(&self, thread: Option<u64>, command: Command) -> Result<String> {
        self.request_with_not_running(thread, command, not_running)
    }

    fn request_with_not_running(
        &self,
        thread: Option<u64>,
        command: Command,
        on_connect_err: fn() -> anyhow::Error,
    ) -> Result<String> {
        let timeout = if matches!(command, Command::Shutdown | Command::Window | Command::CloseWindow) { Duration::from_secs(3) }
            else if matches!(&command, Command::Desktop { method, .. } if method == "hello" || method == "defer_restart") { Duration::from_secs(2) }
            else if matches!(&command, Command::Desktop { method, .. } if method == "snapshot" || method == "act") { Duration::from_secs(30) }
            else { TRANSFER_TIMEOUT + Duration::from_secs(30) };
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], self.port));
        let mut stream = std::net::TcpStream::connect_timeout(&addr, timeout.min(Duration::from_secs(3)))
            .map_err(|_| on_connect_err())?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let request = Request { token: self.token.clone(), thread, command };
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        stream.write_all(&line)?;
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply)?;
        let reply: Reply = serde_json::from_str(&reply).map_err(|_| anyhow!("CodeAny closed the connection"))?;
        if reply.ok { Ok(reply.text) } else { Err(anyhow!(reply.text)) }
    }
}

#[cfg(unix)]
pub(crate) fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 checks process existence without delivering a signal.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(not(unix))]
pub(crate) fn pid_alive(_pid: u32) -> bool {
    false
}

fn is_codeany_serve_cmdline(cmdline: &str) -> bool {
    let lower = cmdline.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    tokens.windows(2).any(|pair| {
        let exe = pair[0].trim_matches(|c| c == '"' || c == '\'');
        let is_codeany_bin = exe == "codeany"
            || exe.ends_with("/codeany")
            || exe.ends_with("\\codeany")
            || exe == "codeany.exe"
            || exe.ends_with("/codeany.exe")
            || exe.ends_with("\\codeany.exe");
        is_codeany_bin && pair[1] == "serve"
    })
}

#[cfg(unix)]
fn is_codeany_serve_process(pid: u32) -> bool {
    if pid <= 1 || pid == std::process::id() {
        return false;
    }
    let Ok(output) = crate::command("ps")
        .args(["-p", &pid.to_string(), "-o", "args="])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    is_codeany_serve_cmdline(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(not(unix))]
fn is_codeany_serve_process(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn wait_for_pid_exit(pid: u32, max_wait: Duration) -> bool {
    let deadline = std::time::Instant::now() + max_wait;
    loop {
        if !pid_alive(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Terminate an unresponsive `codeany serve` process (`SIGTERM`, then `SIGKILL`
/// if it is deadlocked inside a signal handler or teardown), after verifying
/// that the PID genuinely belongs to `codeany serve`.
pub(crate) fn terminate_service_pid(pid: u32, stale_socket: Option<&Socket>) -> Result<()> {
    let cleanup = |stale: Option<&Socket>| {
        crate::serve::remove_pid_file_if_pid(pid);
        crate::sync::remove_core_file_if_pid(pid);
        if let Some(expected) = stale {
            remove_socket_if_matching(&socket_file(), expected);
        } else if crate::serve::lock().is_ok() {
            let _ = std::fs::remove_file(socket_file());
        }
    };

    if !pid_alive(pid) {
        cleanup(stale_socket);
        return Ok(());
    }
    anyhow::ensure!(
        is_codeany_serve_process(pid),
        "refusing to terminate pid {pid}: process is not a CodeAny background service"
    );

    #[cfg(unix)]
    {
        let raw_pid = libc::pid_t::try_from(pid).context("invalid service pid")?;
        // SAFETY: `pid` was verified to be an owned `codeany serve` process.
        unsafe {
            let _ = libc::kill(raw_pid, libc::SIGTERM);
        }
        if !wait_for_pid_exit(pid, Duration::from_secs(3)) {
            eprintln!(
                "codeany: background service pid {pid} did not exit after SIGTERM; sending SIGKILL"
            );
            // SAFETY: escalating to SIGKILL on the verified `codeany serve` process.
            unsafe {
                let _ = libc::kill(raw_pid, libc::SIGKILL);
            }
            if !wait_for_pid_exit(pid, Duration::from_secs(3)) {
                bail!("background service pid {pid} did not exit after SIGKILL");
            }
        }
    }

    cleanup(stale_socket);
    Ok(())
}

static DESKTOP_ENDPOINT: Mutex<Option<Socket>> = Mutex::new(None);

pub fn desktop_hello() -> Result<(Socket, Value)> {
    let socket = Socket::read(&socket_file())?;
    let info = socket.desktop_call("hello", Value::Null)?;
    Ok((socket, info))
}

pub fn use_desktop_endpoint(socket: Socket) {
    *DESKTOP_ENDPOINT.lock().unwrap() = Some(socket);
}

/// Management and desktop RPC are local-only. The peer sync service has
/// its own dispatcher and credentials.
pub fn desktop_call(method: &str, params: Value) -> Result<Value> {
    let reply = request(None, Command::Desktop { method: method.into(), params })?;
    Ok(serde_json::from_str(&reply)?)
}

pub fn stop_core() -> Result<()> {
    current_socket()?.stop_core()
}

pub fn reopen_window() -> Result<()> {
    request_window(None, Command::Window).map(|_| ())
}

fn window_file() -> PathBuf {
    crate::paths::home().join("window.json")
}

pub enum WindowStartup {
    /// This process now owns the desktop window lock.
    Acquired(std::fs::File),
    /// Another desktop instance was already running and has been asked to show its window.
    Reopened,
}

const WINDOW_LOCK_WAIT: Duration = Duration::from_secs(12);
const WINDOW_LOCK_POLL: Duration = Duration::from_millis(150);

fn try_window_lock() -> Result<Option<std::fs::File>> {
    let home = crate::paths::home();
    std::fs::create_dir_all(&home)?;
    let path = home.join("window.lock");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => {
            Err(err).with_context(|| format!("cannot lock {}", path.display()))
        }
    }
}

pub fn window_lock() -> Result<std::fs::File> {
    try_window_lock()?
        .ok_or_else(|| anyhow!("Another CodeAny window is already running"))
}

/// Acquire the desktop single-instance lock, or ask an already-running desktop
/// instance to show its window.
///
/// Retries briefly when `window.lock` is held while `window.json` is not yet
/// reachable — for example while a first launch is starting the background
/// service (especially Windows Task Scheduler / PowerShell startup) or while a
/// closing/updating instance is finishing teardown.
pub fn acquire_or_reopen_window() -> Result<WindowStartup> {
    acquire_or_reopen_with(WINDOW_LOCK_WAIT, WINDOW_LOCK_POLL, try_window_lock, reopen_window)
}

fn acquire_or_reopen_with<L, R>(
    timeout: Duration,
    poll: Duration,
    mut try_lock: L,
    mut reopen: R,
) -> Result<WindowStartup>
where
    L: FnMut() -> Result<Option<std::fs::File>>,
    R: FnMut() -> Result<()>,
{
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(lock) = try_lock()? {
            return Ok(WindowStartup::Acquired(lock));
        }
        let err = match reopen() {
            Ok(()) => return Ok(WindowStartup::Reopened),
            Err(err) => err,
        };
        if std::time::Instant::now() >= deadline {
            bail!(
                "Another CodeAny instance is already starting or not responding ({err:#}).\n\nWait a moment and try again, or close the existing CodeAny process."
            );
        }
        std::thread::sleep(poll);
    }
}

static YIELD: OnceLock<tokio::sync::Notify> = OnceLock::new();
pub async fn yielded() {
    YIELD.get_or_init(tokio::sync::Notify::new).notified().await;
}

pub enum WindowAction { Show, Close }

/// Stop the service from the CLI. A desktop still watching the service
/// exits as well, so its reconnect loop cannot restart the stopped owner.
pub fn stop_from_cli() -> Result<()> {
    let _ = request_window(None, Command::CloseWindow);
    stop_core()
}

static WINDOWS: OnceLock<mpsc::UnboundedSender<WindowAction>> = OnceLock::new();

/// The devices, as `codeany devices` lists them.
pub fn devices() -> Result<String> {
    request(None, Command::Devices)
}

/// Ask `device`'s `codeany` service (`None`: this one's) through the
/// CodeAny running here; the JSON it answers.
pub fn call(device: Option<&str>, method: &str, params: Value) -> Result<Value> {
    let text = request(None, Command::Call { device: device.map(str::to_string), method: method.into(), params })?;
    Ok(serde_json::from_str(&text)?)
}

/// `codeany pair <code>`: connect this machine to the device the
/// authorization code is from (its Settings → Devices), as the app does.
fn pair(code: &str) -> Result<String> {
    let offer: Value = serde_json::from_str(&request(None, Command::Pair { code: code.to_string() })?)?;
    let name = offer["name"].as_str().unwrap_or("the other device").to_string();
    println!("Asked {name} to connect. Accept it there; it shows the code {}", offer["code"].as_str().unwrap_or(""));
    let public_key = offer["public_key"].as_str().unwrap_or_default().to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(10 * 60);
    loop {
        std::thread::sleep(Duration::from_secs(2));
        let done = request(None, Command::PairCheck { public_key: public_key.clone() })?;
        if done == "true" {
            return Ok(format!("Connected to {name}: it can reach this machine now"));
        }
        if std::time::Instant::now() > deadline {
            bail!("{name} did not accept within 10 minutes");
        }
    }
}

fn absolute(cwd: &Path, path: &str) -> PathBuf {
    let path = match path.strip_prefix("~/") {
        Some(rest) => crate::paths::user_home().join(rest),
        None if path == "~" => crate::paths::user_home(),
        None => PathBuf::from(path),
    };
    if path.is_absolute() { path } else { cwd.join(path) }
}

pub fn file_name(path: &Path) -> Result<String> {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("{} names no file", path.display()))
}

/// Where a sent file lands on the device: `dest` as given, or in it when it
/// is a folder (ends in `/`, or is the home or one of its usual folders).
fn remote_destination(dest: Option<&str>, name: &str) -> Result<String> {
    let dest = dest.unwrap_or("~/Downloads/");
    if !(dest.starts_with('/') || dest.starts_with("~/") || dest == "~") {
        bail!("a path on the other device starts with / or ~/ (got {dest})");
    }
    let folder = dest.ends_with('/')
        || matches!(dest.trim_end_matches('/'), "~" | "~/Downloads" | "~/Desktop" | "~/Documents");
    Ok(if folder {
        let base = if dest == "~" { "~/".to_string() } else { format!("{}/", dest.trim_end_matches('/')) };
        format!("{base}{name}")
    } else {
        dest.to_string()
    })
}

// ---- In the app ------------------------------------------------------------

/// A move the app's side must allow.
pub struct Ask {
    pub thread: Option<u64>,
    pub command: Command,
    pub device: String,
    pub reply: oneshot::Sender<Result<String, String>>,
}

static ASKS: OnceLock<mpsc::UnboundedSender<Ask>> = OnceLock::new();

/// Start the desktop window listener (`window.json`) synchronously before the
/// background service attach step so a second desktop launch during startup can
/// immediately signal this instance instead of failing on `window.lock`.
pub fn start_desktop_listener() -> Option<(mpsc::UnboundedReceiver<Ask>, mpsc::UnboundedReceiver<WindowAction>)> {
    let (ask_tx, asks) = mpsc::unbounded::<Ask>();
    if ASKS.set(ask_tx).is_err() {
        return None;
    }
    let (win_tx, windows) = mpsc::unbounded::<WindowAction>();
    let _ = WINDOWS.set(win_tx);
    let listener = match std::net::TcpListener::bind(("127.0.0.1", 0)) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("codeany: the desktop window listener could not bind: {err:#}");
            return Some((asks, windows));
        }
    };
    if let Err(err) = listener.set_nonblocking(true) {
        eprintln!("codeany: the desktop window listener could not configure socket: {err:#}");
        return Some((asks, windows));
    }
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(err) => {
            eprintln!("codeany: the desktop window listener has no local address: {err:#}");
            return Some((asks, windows));
        }
    };
    let token = uuid::Uuid::new_v4().simple().to_string();
    let socket = Socket { port, token: token.clone() };
    if let Err(err) = write_socket_file(&window_file(), &socket) {
        eprintln!("codeany: could not publish window.json: {err:#}");
        return Some((asks, windows));
    }
    *WINDOW_SOCKET.lock().unwrap() = Some(socket);
    let handle = agl_bridge::runtime().spawn(async move {
        match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => accept_loop(listener, token, true).await,
            Err(err) => eprintln!("codeany: the desktop window listener is unavailable: {err:#}"),
        }
    });
    *WINDOW_TASK.lock().unwrap() = Some(handle);
    Some((asks, windows))
}

/// Listen for the command with no window to ask the person: a file moves
/// when the thread asking may change files (Full access, Auto edit), and
/// is refused otherwise. For `codeany serve`; run on the engine's thread.
pub fn start_headless(engine: crate::rt::Model<crate::hub::Engine>) {
    let Some(mut asks) = listen(false) else { return };
    tokio::task::spawn_local(async move {
        while let Some(ask) = asks.next().await {
            let access = engine.read(|e| {
                let shared = e.shared();
                let s = shared.borrow();
                ask.thread.and_then(|id| s.thread(id).map(|t| t.access.clone()))
            });
            let answer = match access.as_deref() {
                Some("full" | "edit") => Ok("allow".into()),
                Some("read_only") => Err("this thread is read only".into()),
                _ => {
                    // The desktop owns the prompt. Never block the engine
                    // thread while waiting for the user's decision.
                    tokio::task::spawn_blocking(move || {
                        let result = request_window(ask.thread, Command::Authorize {
                            device: ask.device, action: Box::new(ask.command),
                        }).map_err(|e| format!("a CodeAny window must approve this transfer: {e}"));
                        let _ = ask.reply.send(result);
                    });
                    continue;
                }
            };
            let _ = ask.reply.send(answer);
        }
    });
}

static HEADLESS_SOCKET: Mutex<Option<Socket>> = Mutex::new(None);
static HEADLESS_TASK: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);
static WINDOW_SOCKET: Mutex<Option<Socket>> = Mutex::new(None);
static WINDOW_TASK: Mutex<Option<tokio::task::JoinHandle<()>>> = Mutex::new(None);

fn write_socket_file(path: &Path, socket: &Socket) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let bytes = serde_json::to_vec(socket)?;
    let mut last_err = None;
    for attempt in 0..5 {
        match agl::config::write_private(path, &bytes) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                #[cfg(windows)]
                {
                    let _ = std::fs::remove_file(path);
                }
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = std::fs::remove_file(tmp);
    Err(last_err.unwrap_or_else(|| anyhow!("write {}", path.display())))
}

fn remove_socket_if_matching(path: &Path, expected: &Socket) {
    if Socket::read(path).ok().as_ref() == Some(expected) {
        let _ = std::fs::remove_file(path);
    }
}

/// Stop accepting local CLI/desktop connections and remove `cli.json` if it
/// still points to this service.
pub fn stop_headless() {
    if let Some(task) = HEADLESS_TASK.lock().unwrap().take() {
        task.abort();
    }
    if let Some(socket) = HEADLESS_SOCKET.lock().unwrap().take() {
        remove_socket_if_matching(&socket_file(), &socket);
    }
}

/// Stop accepting local desktop window commands and remove `window.json` if it
/// still points to this desktop process.
pub fn stop_desktop_listener() {
    if let Some(task) = WINDOW_TASK.lock().unwrap().take() {
        task.abort();
    }
    if let Some(socket) = WINDOW_SOCKET.lock().unwrap().take() {
        remove_socket_if_matching(&window_file(), &socket);
    }
}

/// Serve the command; the person's say on moving files comes through the
/// receiver.
fn listen(window: bool) -> Option<mpsc::UnboundedReceiver<Ask>> {
    let (tx, rx) = mpsc::unbounded::<Ask>();
    if ASKS.set(tx).is_err() {
        return None;
    }
    let handle = agl_bridge::runtime().spawn(async move {
        if let Err(err) = serve(window).await {
            eprintln!("codeany: the device command is unavailable: {err:#}");
        }
    });
    if !window {
        *HEADLESS_TASK.lock().unwrap() = Some(handle);
    }
    Some(rx)
}

async fn serve(window: bool) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let token = uuid::Uuid::new_v4().simple().to_string();
    let socket = Socket { port: listener.local_addr()?.port(), token: token.clone() };
    let path = if window { window_file() } else { socket_file() };
    write_socket_file(&path, &socket)?;
    if !window {
        *HEADLESS_SOCKET.lock().unwrap() = Some(socket);
    }
    accept_loop(listener, token, window).await;
    Ok(())
}

async fn accept_loop(listener: tokio::net::TcpListener, token: String, window: bool) {
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                // Transient resource exhaustion (e.g. EMFILE/ENFILE) must not
                // permanently kill the control listener while the engine holds
                // engine.lock.
                eprintln!("codeany: local control listener accept error: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let token = token.clone();
        tokio::spawn(async move {
            let (read, mut write) = stream.into_split();
            let mut line = String::new();
            if tokio::io::BufReader::new(read).read_line(&mut line).await.is_err() {
                return;
            }
            let mut stop = false;
            let reply = match serde_json::from_str::<Request>(&line) {
                Ok(r) if r.token == token => match if window {
                    handle_window(r.thread, r.command).await
                } else if matches!(r.command, Command::Shutdown) {
                    stop = true;
                    Ok(String::new())
                } else {
                    handle(r.thread, r.command).await
                } {
                    Ok(text) => Reply { ok: true, text },
                    Err(err) => Reply { ok: false, text: format!("{err:#}") },
                },
                _ => Reply { ok: false, text: "not a request from this CodeAny".into() },
            };
            let mut out = serde_json::to_vec(&reply).unwrap_or_default();
            out.push(b'\n');
            let _ = write.write_all(&out).await;
            if stop {
                YIELD.get_or_init(tokio::sync::Notify::new).notify_one();
            }
        });
    }
}

async fn handle_window(thread: Option<u64>, command: Command) -> Result<String> {
    match command {
        Command::Window | Command::CloseWindow => {
            let action = if matches!(command,Command::Window) { WindowAction::Show } else { WindowAction::Close };
            WINDOWS.get().context("window is starting")?.unbounded_send(action)?;
        }
        Command::Authorize { device, action } if matches!(*action, Command::Send { .. } | Command::Fetch { .. }) => {
            let (reply, receiver) = oneshot::channel();
            ASKS.get().context("window is starting")?.unbounded_send(Ask { thread, command: *action, device, reply })
                .map_err(|_| anyhow!("window closed"))?;
            return receiver.await?.map_err(|e| anyhow!(e));
        }
        Command::ApproveAutomation { .. } => {
            let (reply, receiver) = oneshot::channel();
            ASKS.get().context("window is starting")?.unbounded_send(Ask {
                thread,
                command,
                device: String::new(),
                reply,
            })
            .map_err(|_| anyhow!("window closed"))?;
            return receiver.await?.map_err(|e| anyhow!(e));
        }
        _ => bail!("unknown window request"),
    }
    Ok(String::new())
}

/// Ask an open CodeAny Desktop window to approve a browser site or Computer Use
/// app action, returning `"allow"`, `"allow_session"`, or `"allow_always"`.
pub async fn request_automation_approval(kind: &str, target: &str, label: &str, tool: &str) -> Result<String> {
    let cmd = Command::ApproveAutomation {
        kind: kind.to_string(),
        target: target.to_string(),
        label: label.to_string(),
        tool: tool.to_string(),
    };
    tokio::task::spawn_blocking(move || request_window(None, cmd))
        .await
        .map_err(|e| anyhow!("approval task failed: {e}"))?
}

async fn handle(thread: Option<u64>, command: Command) -> Result<String> {
    // What this CodeAny answers itself, without the devices.
    match &command {
        Command::Desktop {method, params} => {
            let value = if method.starts_with("devices.") {
                crate::desktop_devices::serve(method, params.clone()).await?
            } else if method.starts_with("connectors.") {
                crate::connany::serve_desktop(method, params.clone()).await?
            } else if method.starts_with("fastclaw.") {
                crate::fastclaw::serve_desktop(method, params.clone()).await?
            } else if method.starts_with("grok_bot.") {
                crate::grok_bot::serve_desktop(method, params.clone()).await?
            } else if method.starts_with("imc.") {
                crate::imc::serve_desktop(method, params.clone()).await?
            } else if method == "backend.open" {
                crate::agl_bridge::desktop_request(method, params.clone()).await?
            } else {
                crate::desktop_core::request(method, params.clone()).await?
            };
            return Ok(serde_json::to_string(&value)?);
        }
        Command::Call { device: None, method, params } => {
            return Ok(serde_json::to_string(&crate::sync::answer(method.clone(), params.clone()).await?)?);
        }
        Command::Pair { code } => {
            let offer = crate::peer::pair_with_code(code.clone()).await?;
            return Ok(json!({ "name": offer.name, "code": offer.code, "public_key": offer.public_key }).to_string());
        }
        Command::Invite => {
            // Another device connects through this one's sharing.
            if crate::peer::share() != Some(true) {
                crate::remote::set_hosting(true)?;
            }
            let code = crate::peer::new_invite();
            return Ok(format!("{code}\n\nOn the other machine: codeany pair <this code> (or paste it in its Settings → Devices). It works for 10 minutes."));
        }
        Command::Requests => {
            let requests = crate::peer::requests();
            if requests.is_empty() {
                return Ok("No device is asking to connect".into());
            }
            return Ok(requests.iter().map(|r| format!("{}  code {}", r.name, r.code())).collect::<Vec<_>>().join("\n"));
        }
        Command::Accept { query } => {
            let q = query.to_lowercase();
            let requests = crate::peer::requests();
            let found: Vec<_> = requests.iter().filter(|r| r.name.to_lowercase() == q || r.public_key == *query || r.code() == *query).collect();
            let request = match found.as_slice() {
                [one] => *one,
                [] => bail!("no device named {query} is asking to connect (see `codeany requests`)"),
                _ => bail!("several devices are called {query}; accept by code"),
            };
            let name = crate::peer::accept(&request.public_key).ok_or_else(|| anyhow!("that request is gone"))?;
            return Ok(format!("Connected to {name}"));
        }
        Command::PairCheck { public_key } => {
            let done = crate::peer::check(public_key).await?;
            // Connected: this machine serves itself to it from now on.
            if done && crate::peer::share() != Some(true) {
                crate::remote::set_hosting(true)?;
            }
            return Ok(done.to_string());
        }
        _ => {}
    }
    let devices: Vec<remote::Device> = {
        let mut devices: Vec<remote::Device> =
            remote::devices().await.unwrap_or_else(|_| remote::cached_devices()).into_iter().filter(|d| !d.is_self).collect();
        // Servers reached over SSH, by the name given them in Settings.
        devices.extend(crate::ssh::devices());
        devices
    };
    let (device, device_id) = match &command {
        Command::Devices => return Ok(list(&devices).await),
        Command::Pair { .. } | Command::PairCheck { .. } | Command::Invite | Command::Requests | Command::Accept { .. } => {
            unreachable!("answered above")
        }
        Command::Window | Command::CloseWindow | Command::Authorize { .. } | Command::ApproveAutomation { .. } | Command::Desktop { .. } | Command::Shutdown => bail!("unknown service request"),
        // The service, here or on another device: what it answers.
        Command::Call { device, method, params } => {
            let reply = match device {
                None => crate::sync::answer(method.clone(), params.clone()).await?,
                Some(query) => {
                    let d = find(&devices, query)?;
                    if !d.usable() {
                        bail!("{} cannot be reached now", d.name);
                    }
                    agl_bridge::backend_for(Some(&d.id), crate::sync::SERVICE).call(method, params.clone()).await?
                }
            };
            return Ok(serde_json::to_string(&reply)?);
        }
        Command::Send { device, .. } | Command::Fetch { device, .. } => {
            let d = find(&devices, device)?;
            if !d.usable() {
                bail!(
                    "{} cannot be reached now: it must be online, with “Share this machine” on in its Settings → Devices",
                    d.name
                );
            }
            (d.name.clone(), d.id.clone())
        }
    };
    // The person's say, through the app.
    let (tx, rx) = oneshot::channel();
    let asks = ASKS.get().ok_or_else(|| anyhow!("CodeAny is starting"))?;
    asks.unbounded_send(Ask { thread, command: command.clone(), device: device.clone(), reply: tx })
        .map_err(|_| anyhow!("CodeAny is closing"))?;
    rx.await.map_err(|_| anyhow!("CodeAny is closing"))?.map_err(|e| anyhow!(e))?;

    let backend = agl_bridge::backend(Some(&device_id));
    match command {
        Command::Send { local, remote, .. } => {
            let bytes = tokio::fs::read(&local).await.with_context(|| format!("cannot read {}", local.display()))?;
            let size = bytes.len();
            let call = backend.call(
                "fs.write",
                json!({ "path": remote, "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes) }),
            );
            tokio::time::timeout(TRANSFER_TIMEOUT, call).await.map_err(|_| anyhow!("timed out"))??;
            Ok(format!("Sent {} ({}) to {device}: {remote}", local.display(), human_size(size)))
        }
        Command::Fetch { remote, local, .. } => {
            let call = backend.call("fs.read", json!({ "path": remote }));
            let reply = tokio::time::timeout(TRANSFER_TIMEOUT, call).await.map_err(|_| anyhow!("timed out"))??;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(reply["content_base64"].as_str().unwrap_or_default())
                .context("the device sent a broken file")?;
            if let Some(dir) = local.parent() {
                tokio::fs::create_dir_all(dir).await?;
            }
            tokio::fs::write(&local, &bytes).await.with_context(|| format!("cannot write {}", local.display()))?;
            Ok(format!("Fetched {remote} from {device} ({}) to {}", human_size(bytes.len()), local.display()))
        }
        _ => unreachable!(),
    }
}

/// A device by name (any case, or a unique start of it) or id.
fn find<'a>(devices: &'a [remote::Device], query: &str) -> Result<&'a remote::Device> {
    let q = query.trim().to_lowercase();
    if let Some(d) = devices.iter().find(|d| d.name.to_lowercase() == q || d.id == query) {
        return Ok(d);
    }
    let starts: Vec<_> = devices.iter().filter(|d| d.name.to_lowercase().starts_with(&q)).collect();
    match starts.as_slice() {
        [d] => Ok(d),
        [] => {
            let names: Vec<_> = devices.iter().map(|d| d.name.as_str()).collect();
            if names.is_empty() {
                bail!("no other devices are connected (Settings → Devices)")
            }
            bail!("no device called “{query}”; connected: {}", names.join(", "))
        }
        many => bail!("“{query}” could be {}", many.iter().map(|d| d.name.as_str()).collect::<Vec<_>>().join(" or ")),
    }
}

async fn list(devices: &[remote::Device]) -> String {
    if devices.is_empty() {
        return "No other devices are connected (Settings → Devices in CodeAny).".into();
    }
    let mut out = format!("This device: {}\n", remote::this_name());
    for d in devices {
        let state = if d.usable() {
            "online, files can be sent and fetched"
        } else if d.online() {
            "online, not sharing (turn on “Share this machine” there)"
        } else {
            "offline"
        };
        out.push_str(&format!("\n{} ({state})\n", d.name));
        if !d.usable() {
            continue;
        }
        let workspaces = tokio::time::timeout(Duration::from_secs(8), crate::sync::device_workspaces(d.id.clone())).await;
        match workspaces {
            Ok(Ok(list)) if !list.is_empty() => {
                for w in list {
                    out.push_str(&format!("  workspace “{}”\n", w.title));
                    for p in &w.projects {
                        out.push_str(&format!("    {}\n", p.display()));
                    }
                }
            }
            Ok(Ok(_)) => out.push_str("  no workspaces\n"),
            _ => out.push_str("  workspaces unavailable\n"),
        }
    }
    out.trim_end().to_string()
}

fn human_size(bytes: usize) -> String {
    match bytes {
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1 << 20) as f64),
        b if b >= 1 << 10 => format!("{:.1} KB", b as f64 / 1024.),
        b => format!("{b} B"),
    }
}

/// What a new session of thread `id` on this machine is told, when other
/// devices are connected: their names and the command.
pub fn briefing(id: u64, devices: &[String]) -> Option<String> {
    if devices.is_empty() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let exe = shell_quote(&exe.to_string_lossy());
    Some(format!(
        "<codeany-devices>\n\
         CodeAny on this computer is connected to other devices: {names}. \
         Use this command for them (not scp, ssh or Tailscale):\n\
         - {exe} devices --thread {id}   (lists them, whether they are reachable, and their workspaces and project folders)\n\
         - {exe} send --thread {id} <device> <file> [destination]   (destination absolute or ~/…, default ~/Downloads/; end a folder with /)\n\
         - {exe} fetch --thread {id} <device> <path there> [local destination]\n\
         One file of up to 100 MB at a time (zip a folder first). Moving a file may wait for the person to allow it.\n\
         </codeany-devices>\n\n",
        names = devices.join(", "),
    ))
}

fn shell_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c)) {
        s.to_string()
    } else if cfg!(windows) {
        format!("& \"{s}\"")
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        Socket, WindowStartup, acquire_or_reopen_with, is_codeany_serve_cmdline, pid_alive,
        remote_destination, remove_socket_if_matching, write_socket_file,
    };

    fn temp_lock_file() -> (std::path::PathBuf, std::fs::File) {
        let dir = std::env::temp_dir().join(format!("codeany-lock-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("window.lock"))
            .unwrap();
        (dir, file)
    }

    #[test]
    fn window_startup_retries_reopen_while_first_instance_starts() {
        let mut lock_calls = 0usize;
        let mut reopen_calls = 0usize;
        let result = acquire_or_reopen_with(
            Duration::from_secs(2),
            Duration::from_millis(5),
            || {
                lock_calls += 1;
                Ok(None)
            },
            || {
                reopen_calls += 1;
                if reopen_calls < 3 {
                    anyhow::bail!("no CodeAny window is listening");
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(matches!(result, WindowStartup::Reopened));
        assert_eq!(lock_calls, 3);
        assert_eq!(reopen_calls, 3);
    }

    #[test]
    fn window_startup_acquires_lock_after_exiting_instance_releases_it() {
        let (dir, file) = temp_lock_file();
        let mut file = Some(file);
        let mut attempts = 0usize;
        let result = acquire_or_reopen_with(
            Duration::from_secs(2),
            Duration::from_millis(5),
            || {
                attempts += 1;
                if attempts < 3 {
                    Ok(None)
                } else {
                    Ok(file.take())
                }
            },
            || anyhow::bail!("no CodeAny window is listening"),
        )
        .unwrap();
        assert!(matches!(result, WindowStartup::Acquired(_)));
        assert_eq!(attempts, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn window_startup_fails_fast_on_lock_io_error() {
        let mut reopen_calls = 0usize;
        let err = acquire_or_reopen_with(
            Duration::from_secs(5),
            Duration::from_millis(5),
            || anyhow::bail!("permission denied"),
            || {
                reopen_calls += 1;
                Ok(())
            },
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("permission denied"));
        assert_eq!(reopen_calls, 0);
    }

    #[test]
    fn window_startup_timeout_reports_desktop_specific_error() {
        let err = acquire_or_reopen_with(
            Duration::from_millis(20),
            Duration::from_millis(5),
            || Ok(None),
            || anyhow::bail!("no CodeAny window is listening"),
        )
        .err()
        .unwrap();
        let msg = format!("{err:#}");
        assert!(msg.contains("Another CodeAny instance"));
        assert!(msg.contains("no CodeAny window is listening"));
        assert!(!msg.contains("codeany serve"));
    }

    #[test]
    fn write_socket_file_overwrites_existing_entry() {
        let dir = std::env::temp_dir().join(format!("codeany-sock-test-{}", uuid::Uuid::new_v4()));
        let path = dir.join("window.json");
        let first = Socket { port: 11111, token: "first".into() };
        let second = Socket { port: 22222, token: "second".into() };

        write_socket_file(&path, &first).unwrap();
        assert!(Socket::read_window(&path).unwrap() == first);

        write_socket_file(&path, &second).unwrap();
        assert!(Socket::read_window(&path).unwrap() == second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_cmdline_verification_matches_only_codeany_serve() {
        assert!(is_codeany_serve_cmdline("/Applications/CodeAny.app/Contents/MacOS/codeany serve"));
        assert!(is_codeany_serve_cmdline(
            "/Users/me/CodeAny Dev.app/Contents/MacOS/codeany serve"
        ));
        assert!(is_codeany_serve_cmdline("codeany serve"));
        assert!(!is_codeany_serve_cmdline("/Applications/CodeAny.app/Contents/MacOS/codeany"));
        assert!(!is_codeany_serve_cmdline(
            "/Applications/CodeAny.app/Contents/MacOS/codeany __held /bin/sh"
        ));
        assert!(!is_codeany_serve_cmdline("zsh -c 'echo codeany && python3 serve'"));
    }

    #[test]
    fn sent_files_land_in_folders() {
        assert_eq!(remote_destination(None, "a.apk").unwrap(), "~/Downloads/a.apk");
        assert_eq!(remote_destination(Some("~/Desktop"), "a.apk").unwrap(), "~/Desktop/a.apk");
        assert_eq!(remote_destination(Some("/tmp/x/"), "a.apk").unwrap(), "/tmp/x/a.apk");
        assert_eq!(remote_destination(Some("~"), "a.apk").unwrap(), "~/a.apk");
        assert_eq!(remote_destination(Some("~/b.apk"), "a.apk").unwrap(), "~/b.apk");
        assert!(remote_destination(Some("rel/path"), "a.apk").is_err());
    }

    #[test]
    fn socket_cleanup_only_removes_matching_entry() {
        let dir = std::env::temp_dir().join(format!("codeany-cli-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cli.json");
        let ours = Socket { port: 12345, token: "old-token".into() };
        let newer = Socket { port: 12346, token: "new-token".into() };

        std::fs::write(&path, serde_json::to_vec(&newer).unwrap()).unwrap();
        remove_socket_if_matching(&path, &ours);
        assert_eq!(Socket::read(&path).unwrap().token, "new-token");

        remove_socket_if_matching(&path, &newer);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn pid_alive_tracks_current_and_exited_process() {
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(0));
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let child_pid = child.id();
        let _ = child.wait().unwrap();
        assert!(!pid_alive(child_pid));
    }
}
