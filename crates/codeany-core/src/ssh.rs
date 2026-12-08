//! Servers reached through the system OpenSSH client. CodeAny installs its
//! server binary and starts `codeany serve` under the remote account. Both
//! the conversation service and the embedded agent SDK accept connections
//! on loopback. SSH forwards each connection, including its authentication.
//! Existing conversations move to their owner after a durable acknowledgement.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{Arc, LazyLock, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf},
    process::{Child, ChildStdin, ChildStdout, Command},
};

use crate::{
    i18n::{t, tf},
    remote,
};

#[path = "ssh_migration.rs"]
pub(crate) mod migration;

const PREFIX: &str = "ssh:";
/// The SSH-installed copy of CodeAny under the remote home folder.
const REMOTE_DIR: &str = ".codeany/remote";
/// Set for the `ssh` CodeAny starts: the password CodeAny, run again by
/// that `ssh` as its askpass program, answers with.
const ASKPASS_SECRET: &str = "CODEANY_SSH_ASKPASS_SECRET";

/// Long enough to transfer CodeAny on a slow link.
const SETUP_TIMEOUT: Duration = Duration::from_secs(6 * 60);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(25);
const TEST_TIMEOUT: Duration = Duration::from_secs(20);

pub fn is_ssh(machine: &str) -> bool {
    machine.starts_with(PREFIX)
}

// ---- The servers ------------------------------------------------------------

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    /// Whatever OpenSSH does by itself: the agent, the config, default keys.
    #[default]
    Default,
    Password,
    /// Only the key in `identity_file`.
    Identity,
}

/// A server as added in Settings.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub id: String,
    pub name: String,
    /// A host name, an address, or a `Host` of `~/.ssh/config`.
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default)]
    pub auth: Auth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<String>,
    /// Kept so CodeAny can connect again by itself; the file it is saved in
    /// is readable by the user only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// CodeAny runs on the server and keeps its threads and workspaces
    /// there; set once what this machine kept for it has moved there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub core: bool,
}

impl Server {
    pub fn machine(&self) -> String {
        format!("{PREFIX}{}", self.id)
    }

    /// What `ssh` is given: `user@host`, or the host alone.
    pub fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.host),
            None => self.host.clone(),
        }
    }

    /// The destination with its port, for showing.
    pub fn address(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}", self.destination()),
            None => self.destination(),
        }
    }

    /// Nothing `ssh` would read as an option or as several arguments, and
    /// what its way of signing in needs.
    fn check(&self) -> Result<()> {
        let plain = |s: &str, max: usize| {
            !s.is_empty() && s.len() <= max && !s.starts_with('-') && !s.contains(|c: char| c.is_whitespace() || c.is_control() || c == '@')
        };
        if self.name.trim().is_empty() || self.name.len() > 100 {
            bail!(t("Give the server a name."));
        }
        if !plain(&self.host, 255) || self.user.as_deref().is_some_and(|user| !plain(user, 100)) {
            bail!(t("That is not an SSH host. Use host.com or user@host.com."));
        }
        if self.port == Some(0) {
            bail!(t("The SSH port is a number from 1 to 65535."));
        }
        match self.auth {
            Auth::Password if self.password.as_deref().unwrap_or_default().is_empty() => bail!(t("Type the password.")),
            Auth::Identity if self.identity_file.as_deref().unwrap_or_default().trim().is_empty() => {
                bail!(t("Give the path of the identity file."))
            }
            _ => Ok(()),
        }
    }

    /// Whether `other` is reached and signed in to the same way.
    fn same_connection(&self, other: &Server) -> bool {
        (&self.host, &self.user, self.port, self.auth, &self.identity_file, &self.password)
            == (&other.host, &other.user, other.port, other.auth, &other.identity_file, &other.password)
    }
}

/// A server taken out of Settings: the machine it was, and where. Its
/// workspace and conversations stay behind under that machine, so adding
/// the same server again takes the id back and they work again.
#[derive(Clone, Serialize, Deserialize)]
struct Removed {
    id: String,
    host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    port: Option<u16>,
    #[serde(default)]
    core: bool,
}

impl Removed {
    /// Whether `server` is the one this was: the same user at the same
    /// place (no port is port 22).
    fn was(&self, server: &Server) -> bool {
        (&self.host, &self.user, self.port.unwrap_or(22)) == (&server.host, &server.user, server.port.unwrap_or(22))
    }
}

/// How many removed servers are remembered.
const MAX_REMOVED: usize = 50;

#[derive(Clone, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    servers: Vec<Server>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    removed: Vec<Removed>,
}

fn read_saved() -> Option<Saved> {
    let mut saved: Saved = serde_json::from_slice(&std::fs::read(path()).ok()?).ok()?;
    saved.servers.retain(|s| !s.id.is_empty() && s.check().is_ok());
    Some(saved)
}

static SAVED: LazyLock<Mutex<Saved>> = LazyLock::new(|| Mutex::new(read_saved().unwrap_or_default()));
static FILE_STAMP: Mutex<Option<(std::time::SystemTime, u64)>> = Mutex::new(None);

/// The desktop client and the service share this private config. Only the
/// service writes it. Readers pick up its atomic replacements.
fn saved() -> std::sync::MutexGuard<'static, Saved> {
    let mut saved = SAVED.lock().unwrap();
    let current = std::fs::metadata(path()).ok().and_then(|m| Some((m.modified().ok()?, m.len())));
    let mut stamp = FILE_STAMP.lock().unwrap();
    if current != *stamp {
        if let Some(config) = read_saved() {
            *saved = config;
            *stamp = current;
        } else if current.is_none() {
            *saved = Saved::default();
            *stamp = None;
        }
    }
    saved
}

fn path() -> PathBuf {
    crate::paths::home().join("ssh.json")
}

fn store(saved: &Saved) -> Result<()> {
    std::fs::create_dir_all(crate::paths::home())?;
    // It may hold passwords: for the user's eyes only.
    agl::config::write_private(&path(), &serde_json::to_vec_pretty(saved)?)
}

pub fn servers() -> Vec<Server> {
    saved().servers.clone()
}

pub fn server_of(machine: &str) -> Option<Server> {
    let id = machine.strip_prefix(PREFIX)?;
    saved().servers.iter().find(|s| s.id == id).cloned()
}

/// The name of server `machine`, while it is still in Settings.
pub fn name_of(machine: &str) -> Option<String> {
    server_of(machine).map(|s| s.name)
}

/// Add `server`, or change the one with its id (an empty id makes a new
/// one); the server as saved.
pub fn save(mut server: Server) -> Result<Server> {
    server.name = server.name.trim().to_string();
    server.identity_file = server.identity_file.map(|f| f.trim().to_string()).filter(|_| server.auth == Auth::Identity);
    server.password = server.password.filter(|_| server.auth == Auth::Password);
    server.check()?;
    let mut saved = saved();
    let mut next = saved.clone();
    let reconnect = match next.servers.iter_mut().find(|s| !server.id.is_empty() && s.id == server.id) {
        Some(existing) => {
            let changed = !existing.same_connection(&server);
            // Its threads are on the machine it pointed at: another one
            // keeps none yet.
            if !existing.core && (&existing.host, &existing.user, existing.port.unwrap_or(22)) != (&server.host, &server.user, server.port.unwrap_or(22)) {
                bail!("Add a new server for this address so the existing conversations stay with their original host.");
            }
            server.core = existing.core;
            *existing = server.clone();
            changed
        }
        None => {
            // One that was here before is the same machine again, and what
            // it left behind is its own once more.
            (server.id, server.core) = match next.removed.iter().position(|r| r.was(&server)) {
                Some(at) => { let old = next.removed.remove(at); (old.id, old.core) }
                None => (uuid::Uuid::new_v4().simple().to_string(), true),
            };
            next.servers.push(server.clone());
            true
        }
    };
    store(&next)?;
    *saved = next;
    drop(saved);
    // The connection it had is to wherever it pointed before; one that
    // came back had given up on it.
    if reconnect {
        ENDPOINTS.lock().unwrap().remove(&server.id);
        PTY_UNSUPPORTED.lock().unwrap().remove(&server.id);
        CORE_TRIED.lock().unwrap().remove(&server.id);
        AUTO_SHARED.lock().unwrap().retain(|(sid, _)| sid != &server.id);
        crate::agl_bridge::forget(&server.machine());
    }
    Ok(server)
}

/// Take the server out of Settings. What CodeAny installed on it stays,
/// and so do its workspace and conversations here.
pub fn remove(id: &str) -> Result<()> {
    let mut saved = saved();
    let mut next = saved.clone();
    if let Some(at) = next.servers.iter().position(|s| s.id == id) {
        let server = next.servers.remove(at);
        next.removed.retain(|r| !r.was(&server));
        next.removed.push(Removed { id: server.id, host: server.host, user: server.user, port: server.port, core: server.core });
        let extra = next.removed.len().saturating_sub(MAX_REMOVED);
        next.removed.drain(..extra);
    }
    store(&next)?;
    *saved = next;
    drop(saved);
    ENDPOINTS.lock().unwrap().remove(id);
    PTY_UNSUPPORTED.lock().unwrap().remove(id);
    CORE_TRIED.lock().unwrap().remove(id);
    AUTO_SHARED.lock().unwrap().retain(|(sid, _)| sid != id);
    crate::agl_bridge::forget(&format!("{PREFIX}{id}"));
    Ok(())
}

/// When each server was last asked whether CodeAny runs there, by id.
static CORE_TRIED: LazyLock<Mutex<HashMap<String, std::time::Instant>>> = LazyLock::new(Default::default);
/// `(server_id, account_device_id)` pairs already submitted for automatic
/// relay enrollment during this process lifetime.
static AUTO_SHARED: LazyLock<Mutex<HashSet<(String, String)>>> = LazyLock::new(Default::default);

/// Whether to ask server `id` again whether CodeAny runs there (it sets
/// up over SSH: not every few seconds).
pub fn try_core_due(id: &str) -> bool {
    let mut tried = CORE_TRIED.lock().unwrap();
    let due = tried.get(id).is_none_or(|at| at.elapsed() > Duration::from_secs(30));
    if due {
        tried.insert(id.to_string(), std::time::Instant::now());
    }
    due
}

/// Whether CodeAny on server `machine` keeps its threads and workspaces
/// (they are not kept here, and requests about them go there).
pub fn keeps_own(machine: &str) -> bool {
    let Some(id) = machine.strip_prefix(PREFIX) else { return false };
    let saved = saved();
    saved.servers.iter().find(|s| s.id == id).map(|s| s.core)
        .or_else(|| saved.removed.iter().find(|s| s.id == id).map(|s| s.core)).unwrap_or(false)
}

/// What this machine kept for `machine` moved there: from now on the server
/// keeps its threads and workspaces.
pub fn set_keeps_own(expected: &Server) -> Result<()> {
    let mut saved = saved();
    let mut next = saved.clone();
    let server = next.servers.iter_mut().find(|s| s.id == expected.id && s.same_connection(expected))
        .ok_or_else(|| anyhow!("the SSH server changed during migration"))?;
    server.core = true;
    store(&next)?;
    *saved = next;
    Ok(())
}

/// The servers, as machines agents can run on. Whether one answers shows
/// when it is used: nothing here connects.
pub fn devices() -> Vec<remote::Device> {
    servers()
        .into_iter()
        .map(|server| remote::Device {
            id: server.machine(),
            name: server.name,
            app: None,
            is_self: false,
            via_account: false,
            account_online: false,
            shares: true,
            peer: None,
            requires_pairing: false,
            direct: None,
            relay_rtt: None,
            last_seen_at: None,
            ssh: true,
            version: None,
            self_update: false,
            server: false,
        })
        .collect()
}

// ---- Running ssh ------------------------------------------------------------

/// `ssh` runs CodeAny again to ask for a password (`SSH_ASKPASS`): answer
/// with the one it was started with, and say so with an exit code. `None`
/// when this launch is not that.
pub fn askpass() -> Option<i32> {
    let secret = std::env::var(ASKPASS_SECRET).ok()?;
    println!("{secret}");
    Some(0)
}

fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => crate::paths::user_home().join(rest),
        None if path == "~" => crate::paths::user_home(),
        None => PathBuf::from(path),
    }
}

/// The options and environment that reach and sign in to `server`, before
/// the destination. `prompts`: a person is there to answer what `ssh` asks
/// (a terminal); otherwise it must never ask, as nobody would see it.
fn options(server: &Server, prompts: bool) -> (Vec<String>, Vec<(String, String)>) {
    let mut args: Vec<String> = Vec::new();
    let mut env = Vec::new();
    let mut option = |value: &str| args.extend(["-o".to_string(), value.to_string()]);
    option("ConnectTimeout=10");
    option("ServerAliveInterval=15");
    option("ServerAliveCountMax=3");
    // A server added by its address is trusted on first use, as nobody is
    // there to confirm its key; a key that changes later is still refused.
    option("StrictHostKeyChecking=accept-new");
    match server.auth {
        Auth::Password => {
            option("BatchMode=no");
            option("PubkeyAuthentication=no");
            // In this order: macOS sshd leaves the second way hanging the other way round.
            option("PreferredAuthentications=keyboard-interactive,password");
            option("NumberOfPasswordPrompts=1");
            if let (Some(password), Ok(exe)) = (&server.password, std::env::current_exe()) {
                env.push(("SSH_ASKPASS".to_string(), exe.to_string_lossy().into_owned()));
                env.push(("SSH_ASKPASS_REQUIRE".to_string(), "force".to_string()));
                env.push((ASKPASS_SECRET.to_string(), password.clone()));
                // An OpenSSH from before SSH_ASKPASS_REQUIRE asks only with a display.
                if std::env::var_os("DISPLAY").is_none() {
                    env.push(("DISPLAY".to_string(), ":0".to_string()));
                }
            }
        }
        Auth::Identity => {
            option("IdentitiesOnly=yes");
            if !prompts {
                option("BatchMode=yes");
            }
        }
        Auth::Default => {
            if !prompts {
                option("BatchMode=yes");
            }
        }
    }
    if let Some(file) = server.identity_file.as_deref().filter(|_| server.auth == Auth::Identity) {
        args.extend(["-i".to_string(), expand_home(file).to_string_lossy().into_owned()]);
    }
    if let Some(port) = server.port {
        args.extend(["-p".to_string(), port.to_string()]);
    }
    (args, env)
}

/// `ssh` to `server`, never asking. `CODEANY_SSH` names another program,
/// for tests.
fn ssh(server: &Server) -> Command {
    let program = std::env::var_os("CODEANY_SSH").filter(|p| !p.is_empty()).unwrap_or_else(|| "ssh".into());
    let (args, env) = options(server, false);
    let mut command = Command::new(program);
    command.arg("-T").args(args).envs(env);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command.kill_on_drop(true);
    command
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn shell_command(server: &Server, cwd: Option<&Path>, bot: Option<&str>, thread: Option<u64>) -> Option<String> {
    if let Some(cwd) = cwd.filter(|path| !path.as_os_str().is_empty()) {
        let raw = cwd.to_string_lossy();
        let (dir, argument) = if raw == "~" {
            ("$HOME", "")
        } else if let Some(rest) = raw.strip_prefix("~/") {
            ("$HOME/$1", rest)
        } else {
            ("$1", raw.as_ref())
        };
        let argument = shell_single_quote(argument);
        return Some(format!(r#"sh -c 'cd -- "{dir}" && exec "${{SHELL:-/bin/sh}}" -l' sh {argument}"#));
    }
    let dir = if let Some(bot) = bot.filter(|id| crate::desktop_core::check_profile_id(id).is_ok()) {
        format!("$HOME/.codeany/bots/{bot}/workspace")
    } else if server.core {
        // The SSH setup starts the core with CODEANY_HOME=$HOME/.codeany.
        format!("$HOME/.codeany/threads/{}", thread?)
    } else {
        format!("$HOME/{REMOTE_DIR}/threads/{}", thread?)
    };
    Some(format!(
        r#"sh -c 'dir="{dir}"; mkdir -p "$dir" && cd -- "$dir" && exec "${{SHELL:-/bin/sh}}" -l'"#
    ))
}

/// A shell on server `machine` in `cwd` (or `bot`'s workspace / plain chat
/// `thread`'s folder when `cwd` is `None`), for a terminal here: the program,
/// its arguments and its environment.
pub fn shell(
    machine: &str,
    cwd: Option<&Path>,
    bot: Option<&str>,
    thread: Option<u64>,
) -> Option<(String, Vec<String>, Vec<(String, String)>)> {
    let server = server_of(machine)?;
    let (mut args, env) = options(&server, true);
    args.push("-t".into());
    args.push(server.destination());
    if let Some(command) = shell_command(&server, cwd, bot, thread) {
        args.push(command);
    }
    Some(("ssh".into(), args, env))
}

/// Run `command` on SSH server `machine` inside an interactive PTY (`ssh -t`).
/// When `keep_open` is true, drops into a login shell after the command exits;
/// otherwise exits with the command's own exit code.
pub fn shell_with_command(
    machine: &str,
    command: &str,
    keep_open: bool,
) -> Option<(String, Vec<String>, Vec<(String, String)>)> {
    let server = server_of(machine)?;
    let (mut args, env) = options(&server, true);
    args.push("-t".into());
    args.push(server.destination());
    let script = if keep_open {
        format!(r#"{command}; exec "${{SHELL:-/bin/sh}}" -l"#)
    } else {
        command.to_string()
    };
    args.push(format!("sh -lc {}", shell_single_quote(&script)));
    Some(("ssh".into(), args, env))
}

/// What `ssh` said, as something to show: what to do about the failures
/// that are the user's to fix, else its last line.
fn explain(server: &Server, stderr: &str) -> String {
    let said = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).next_back().unwrap_or("ssh failed").to_string();
    let args = [("name", server.name.clone()), ("host", server.host.clone())];
    if stderr.contains("Host key verification failed") || stderr.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
        return tf(
            "The host key of {name} is not the one it had before. If the server was reinstalled, run `ssh-keygen -R {host}` in a terminal and try again.",
            &args,
        );
    }
    if stderr.contains("Permission denied") {
        return match server.auth {
            Auth::Password => tf("{name} did not accept the password.", &args),
            Auth::Identity => tf("{name} did not accept the identity file. A key with a passphrase must be in your SSH agent.", &args),
            Auth::Default => tf(
                "{name} refused the sign-in. Check the user name, and that your SSH key or agent is accepted there; or sign in with a password or an identity file.",
                &args,
            ),
        };
    }
    if dropped(stderr) {
        return tf(
            "{name} closed the connection before the sign-in, several times in a row. Its SSH service or the network on the way may be limiting new connections; try again in a moment.",
            &args,
        );
    }
    if stderr.contains("administratively prohibited") {
        return tf("{name} does not allow TCP forwarding (AllowTcpForwarding), which CodeAny needs to reach its agents.", &args);
    }
    said
}

/// Whether `ssh` was hung up on before it could sign in: a busy server
/// sheds new connections (`MaxStartups`), and some networks cut them now
/// and then. Nothing ran yet, and the next try usually gets through.
fn dropped(stderr: &str) -> bool {
    ["kex_exchange_identification", "Connection closed by ", "Connection reset by "].iter().any(|sign| stderr.contains(sign))
}

/// An attempt that was [`dropped`], with what to show if they all are.
#[derive(Debug)]
struct Dropped(String);

impl std::fmt::Display for Dropped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Dropped {}

/// How long to wait before trying again what failed with `err`: only what
/// was [`Dropped`], and six tries in all, some eight seconds: a server under a
/// password-guessing attack sheds new connections in bursts.
fn retry_after(err: &anyhow::Error, tries: &mut u32) -> Option<Duration> {
    (err.is::<Dropped>() && *tries < 5).then(|| {
        *tries += 1;
        Duration::from_millis(500) * *tries
    })
}

/// Run `command` on `server`, feeding it `input`; what it printed.
async fn run(server: &Server, command: &str, input: Vec<u8>, timeout: Duration) -> Result<String> {
    let mut tries = 0;
    loop {
        match run_once(server, command, input.clone(), timeout).await {
            Err(err) => match retry_after(&err, &mut tries) {
                Some(wait) => tokio::time::sleep(wait).await,
                None => return Err(err),
            },
            ok => return ok,
        }
    }
}

async fn run_once(server: &Server, command: &str, input: Vec<u8>, timeout: Duration) -> Result<String> {
    let mut child = ssh(server)
        .arg(server.destination())
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(t("cannot run ssh; is OpenSSH installed?"))?;
    let mut stdin = child.stdin.take().expect("piped");
    let feed = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
        let _ = stdin.shutdown().await;
    });
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| anyhow!(tf("{name} did not answer in time", &[("name", server.name.clone())])))??;
    feed.abort();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if dropped(&stderr) {
            return Err(Dropped(explain(server, &stderr)).into());
        }
        bail!(explain(server, &stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The server package for a platform reported by `uname -sm`.
fn target_of(system: &str) -> Option<&'static str> {
    let mut words = system.split_whitespace();
    match (words.next()?, words.next()?) {
        ("Linux", "x86_64" | "amd64") => Some("linux_x86_64"),
        ("Linux", "aarch64" | "arm64") => Some("linux_aarch64"),
        ("Darwin", "arm64" | "aarch64") => Some("macos_aarch64"),
        ("Darwin", "x86_64") => Some("macos_x86_64"),
        _ => None,
    }
}

/// Sign in to `server` as a connection would, without installing
/// anything: what it runs (`Linux x86_64`), or why it cannot be used.
pub fn test(server: Server) -> impl Future<Output = Result<String>> + Send + 'static {
    crate::agl_bridge::spawn(async move {
        server.check()?;
        let out = run(&server, "uname -sm", Vec::new(), TEST_TIMEOUT).await?;
        // After whatever a login shell printed first.
        let system = out.lines().map(str::trim).filter(|l| !l.is_empty()).next_back().unwrap_or_default().to_string();
        if target_of(&system).is_none() {
            bail!(tf("Signed in, but CodeAny cannot run agents on this kind of server yet ({system}).", &[("system", system)]));
        }
        Ok(system)
    })
}

// ---- Setting a server up ----------------------------------------------------

/// Authenticated loopback listeners, owned by the same CodeAny process.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct Endpoint {
    port: u16,
    token: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct Endpoints {
    #[serde(flatten)]
    core: Endpoint,
    agent: Endpoint,
}

static ENDPOINTS: LazyLock<Mutex<HashMap<String, Endpoints>>> = LazyLock::new(Default::default);
/// Servers whose currently running `codeany serve` did not confirm `/pty`
/// support in its WebSocket handshake, keyed by server id -> endpoint snapshot.
static PTY_UNSUPPORTED: LazyLock<Mutex<HashMap<String, Endpoints>>> = LazyLock::new(Default::default);
static SETTING_UP: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Default::default);

/// Stable marker for an SSH server whose `codeany serve` is older than `/pty`
/// support, preserved even across local desktop IPC error serialization.
const PTY_UNSUPPORTED_ERR: &str = "remote SSH server does not support persistent PTY yet";

#[derive(Debug)]
struct PtyUnsupported;

impl std::fmt::Display for PtyUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(PTY_UNSUPPORTED_ERR)
    }
}

impl std::error::Error for PtyUnsupported {}

/// Whether `err` means the remote SSH server (or an un-restarted local engine)
/// cannot tunnel `codeany.pty` over SSH yet, so the terminal view should fall
/// back to a direct `ssh -t` shell.
pub fn is_pty_unsupported(err: &anyhow::Error) -> bool {
    if err.chain().any(|cause| cause.is::<PtyUnsupported>()) {
        return true;
    }
    let msg = format!("{err:#}");
    msg.contains(PTY_UNSUPPORTED_ERR)
        || msg.contains("not available on a server reached over SSH")
        || msg.contains(t("not available on a server reached over SSH"))
}

enum Setup {
    Ready(Endpoints),
    NeedUpload(String),
}

fn parse_setup(output: &str) -> Result<Setup> {
    for line in output.lines().rev() {
        if let Some(info) = line.strip_prefix("CODEANY_CORE ") {
            let endpoints: Endpoints = serde_json::from_str(info).context("CodeAny returned an invalid service address")?;
            if [&endpoints.core, &endpoints.agent].iter().any(|e| e.port == 0 || e.token.is_empty()) {
                bail!("CodeAny returned an incomplete service address");
            }
            return Ok(Setup::Ready(endpoints));
        }
        if let Some(target) = line.strip_prefix("CODEANY_NEED_UPLOAD ") {
            if ["linux_x86_64", "linux_aarch64", "macos_aarch64", "macos_x86_64"].contains(&target) {
                return Ok(Setup::NeedUpload(target.to_string()));
            }
            bail!("CodeAny has no server package for {target}");
        }
    }
    bail!(t("the server did not start its agent service"))
}

struct CorePackage {
    version: String,
    source: CorePackageSource,
}

enum CorePackageSource {
    Local(Vec<u8>),
    Remote { url: String, sha256: String },
}

fn is_valid_server_version(version: &str) -> bool {
    version.split('.').count() == 3
        && version.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

async fn setup(server: &Server) -> Result<Endpoints> {
    let script = include_bytes!("../../../packaging/ssh/serve.sh");
    let upload = format!("package-{}", uuid::Uuid::new_v4().simple());
    let own_version = env!("CARGO_PKG_VERSION");
    let cdn = crate::paths::server_cdn();
    let escaped_cdn = cdn.replace('\'', "'\\''");
    let start = async |version: &str| {
        let command = format!("sh -s -- '{version}' '{escaped_cdn}' '{upload}'");
        parse_setup(&run(server, &command, script.to_vec(), SETUP_TIMEOUT).await?)
    };
    let target = match start(own_version).await? {
        Setup::Ready(endpoints) => return Ok(endpoints),
        Setup::NeedUpload(target) => target,
    };
    let client = reqwest::Client::builder().connect_timeout(Duration::from_secs(20)).timeout(SETUP_TIMEOUT).build()?;
    let core = resolve_core(&client, &cdn, &target, own_version).await?;
    // If our exact version is not on the CDN yet and we fell back to the latest
    // published server release, let the remote server use an existing install or
    // fetch that version directly before uploading through the desktop.
    if core.version != own_version
        && let Setup::Ready(endpoints) = start(&core.version).await?
    {
        return Ok(endpoints);
    }
    let package = fetch_core(&client, core.source).await?;
    let receive = format!(r#"umask 077; cd "$HOME/{REMOTE_DIR}" && cat > '{upload}'"#);
    run(server, &receive, package, SETUP_TIMEOUT).await?;
    let result = start(&core.version).await;
    // If another client installed CodeAny in the meantime our upload was unused.
    let _ = run(server, &format!(r#"rm -f "$HOME/{REMOTE_DIR}/{upload}""#), Vec::new(), TEST_TIMEOUT).await;
    match result? {
        Setup::Ready(endpoints) => Ok(endpoints),
        Setup::NeedUpload(_) => bail!(t("the server could not install its agent service")),
    }
}

/// Resolve the server package for `target` (`linux_x86_64`…): prefers `own_version`,
/// falling back to `releases/server/latest.txt` when `own_version` is not published
/// on the CDN yet (HTTP 404). `CODEANY_SERVER_PACKAGE` names a local package instead.
async fn resolve_core(client: &reqwest::Client, cdn: &str, target: &str, own_version: &str) -> Result<CorePackage> {
    if let Ok(path) = std::env::var("CODEANY_SERVER_PACKAGE") {
        let bytes = std::fs::read(&path).with_context(|| format!("cannot read {path}"))?;
        return Ok(CorePackage { version: own_version.to_string(), source: CorePackageSource::Local(bytes) });
    }
    let cdn = cdn.trim_end_matches('/');
    let url = format!("{cdn}/releases/{own_version}/codeany-server_{own_version}_{target}.tar.gz");
    let sha_url = format!("{url}.sha256");
    let resp = client.get(&sha_url).send().await.with_context(|| format!("no CodeAny for servers at {url}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND
        && let Some(fallback) = resolve_latest_core(client, cdn, target).await?
    {
        return Ok(fallback);
    }
    let want = resp
        .error_for_status()
        .with_context(|| format!("no CodeAny for servers at {url}"))?
        .bytes()
        .await
        .with_context(|| format!("no CodeAny for servers at {url}"))?;
    let sha256 = String::from_utf8_lossy(&want).split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
    Ok(CorePackage { version: own_version.to_string(), source: CorePackageSource::Remote { url, sha256 } })
}

async fn resolve_latest_core(client: &reqwest::Client, cdn: &str, target: &str) -> Result<Option<CorePackage>> {
    let index_url = format!("{cdn}/releases/server/latest.txt");
    let resp = match client.get(&index_url).header("Cache-Control", "no-cache").send().await {
        Ok(resp) if resp.status().is_success() => resp,
        _ => return Ok(None),
    };
    let Ok(body) = resp.text().await else { return Ok(None) };
    let index_target = target.replacen('_', "-", 1);
    let Some(release) = crate::server_updater::parse_server_index(&body, &index_target, cdn)? else {
        return Ok(None);
    };
    if !is_valid_server_version(&release.version) {
        bail!("invalid server version in release index: {}", release.version);
    }
    Ok(Some(CorePackage {
        version: release.version,
        source: CorePackageSource::Remote { url: release.url, sha256: release.sha256.to_ascii_lowercase() },
    }))
}

async fn fetch_core(client: &reqwest::Client, source: CorePackageSource) -> Result<Vec<u8>> {
    use sha2::Digest as _;
    match source {
        CorePackageSource::Local(bytes) => Ok(bytes),
        CorePackageSource::Remote { url, sha256 } => {
            let bytes = client
                .get(&url)
                .send()
                .await
                .with_context(|| format!("cannot download {url}"))?
                .error_for_status()
                .with_context(|| format!("cannot download {url}"))?
                .bytes()
                .await
                .with_context(|| format!("cannot download {url}"))?
                .to_vec();
            let sum = sha2::Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
            if sum != sha256 {
                bail!("checksum mismatch for {url}");
            }
            Ok(bytes)
        }
    }
}

// ---- Connecting -------------------------------------------------------------

/// `ssh -W` as one stream: what is written goes to the server's port, what
/// it answers is read. Dropping it ends the `ssh`.
struct Pipe {
    stdin: ChildStdin,
    stdout: ChildStdout,
    _child: Child,
}

impl AsyncRead for Pipe {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for Pipe {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TunnelTarget {
    Agent,
    Core,
    Browser,
    Pty,
}

async fn tunnel(server: &Server, endpoints: &Endpoints, target: TunnelTarget) -> Result<remote::Ws> {
    let (endpoint, path) = match target {
        TunnelTarget::Agent => (&endpoints.agent, "ws"),
        TunnelTarget::Core => (&endpoints.core, "sync"),
        TunnelTarget::Browser => (&endpoints.core, "browser"),
        TunnelTarget::Pty => (&endpoints.core, "pty"),
    };
    let mut url = url::Url::parse(&format!("ws://127.0.0.1:{}/{path}", endpoint.port))?;
    url.query_pairs_mut().append_pair("token", &endpoint.token);
    let mut tries = 0;
    loop {
        match tunnel_once(server, endpoint, url.as_str(), target).await {
            Err(err) => match retry_after(&err, &mut tries) {
                Some(wait) => tokio::time::sleep(wait).await,
                None => return Err(err),
            },
            ok => return ok,
        }
    }
}

async fn tunnel_once(server: &Server, endpoint: &Endpoint, url: &str, target: TunnelTarget) -> Result<remote::Ws> {
    let mut child = ssh(server)
        .arg("-W")
        .arg(format!("127.0.0.1:{}", endpoint.port))
        .arg(server.destination())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(t("cannot run ssh; is OpenSSH installed?"))?;
    let mut stderr = child.stderr.take().expect("piped");
    let pipe = Pipe { stdin: child.stdin.take().expect("piped"), stdout: child.stdout.take().expect("piped"), _child: child };
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, tokio_tungstenite::client_async(url, pipe)).await {
        Ok(Ok((ws, resp))) => {
            if target == TunnelTarget::Pty {
                let confirmed = resp
                    .headers()
                    .get("x-codeany-service")
                    .and_then(|v| v.to_str().ok())
                    == Some("pty");
                if !confirmed {
                    drop(ws);
                    return Err(PtyUnsupported.into());
                }
            }
            // Nothing reads what ssh says from here on; it must not fill up.
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            });
            Ok(Box::new(ws))
        }
        // The pipe is dropped by now, so ssh has ended and said its piece.
        failed => {
            let mut said = String::new();
            let _ = tokio::time::timeout(Duration::from_secs(2), stderr.read_to_string(&mut said)).await;
            if dropped(&said) {
                return Err(Dropped(explain(server, &said)).into());
            }
            if !said.trim().is_empty() {
                bail!(explain(server, &said));
            }
            match failed {
                Ok(Err(err)) => Err(anyhow!(err).context("the server's agent service did not answer")),
                _ => bail!(tf("{name} did not answer in time", &[("name", server.name.clone())])),
            }
        }
    }
}

fn removed() -> anyhow::Error {
    anyhow!(t("this server was removed from Settings → Devices"))
}

/// Forward to one of the services embedded in the remote CodeAny
/// process. Concurrent first connections share the installation and startup.
pub async fn connect(machine: &str, core: bool) -> Result<remote::Ws> {
    connect_target(machine, if core { TunnelTarget::Core } else { TunnelTarget::Agent }).await
}

/// Forward to the remote server's headless Chromium browser stream over SSH.
pub async fn connect_browser(machine: &str) -> Result<remote::Ws> {
    connect_target(machine, TunnelTarget::Browser).await
}

/// Forward to the remote server's persistent terminal multiplexer over SSH.
pub async fn connect_pty(machine: &str) -> Result<remote::Ws> {
    connect_target(machine, TunnelTarget::Pty).await
}

async fn connect_target(machine: &str, target: TunnelTarget) -> Result<remote::Ws> {
    let server = server_of(machine).ok_or_else(removed)?;
    let lock = SETTING_UP.lock().unwrap().entry(server.id.clone()).or_default().clone();
    let _guard = lock.lock().await;
    let cached = ENDPOINTS.lock().unwrap().get(&server.id).cloned();
    let mut had_pty_unsupported = false;
    if let Some(known) = cached {
        match tunnel(&server, &known, target).await {
            Ok(ws) => {
                drop(_guard);
                spawn_auto_share(server);
                return Ok(ws);
            }
            Err(err) if err.is::<PtyUnsupported>() => {
                if PTY_UNSUPPORTED.lock().unwrap().get(&server.id) == Some(&known) {
                    return Err(err);
                }
                had_pty_unsupported = true;
            }
            Err(_) => {
                ENDPOINTS.lock().unwrap().remove(&server.id);
                PTY_UNSUPPORTED.lock().unwrap().remove(&server.id);
            }
        }
    }
    let endpoints = match setup(&server).await {
        Ok(endpoints) => endpoints,
        Err(err) => {
            if had_pty_unsupported {
                if let Some(known) = ENDPOINTS.lock().unwrap().get(&server.id).cloned() {
                    PTY_UNSUPPORTED.lock().unwrap().insert(server.id.clone(), known);
                }
                return Err(PtyUnsupported.into());
            }
            return Err(err);
        }
    };
    if server_of(machine).is_none_or(|now| !now.same_connection(&server)) {
        bail!("the SSH server changed during connection");
    }
    ENDPOINTS.lock().unwrap().insert(server.id.clone(), endpoints.clone());
    match tunnel(&server, &endpoints, target).await {
        Ok(ws) => {
            if target == TunnelTarget::Pty {
                PTY_UNSUPPORTED.lock().unwrap().remove(&server.id);
            }
            drop(_guard);
            spawn_auto_share(server);
            Ok(ws)
        }
        Err(err) => {
            if err.is::<PtyUnsupported>() {
                PTY_UNSUPPORTED.lock().unwrap().insert(server.id.clone(), endpoints);
            }
            Err(err)
        }
    }
}

async fn enroll_connected_server(server: &Server) -> Result<String> {
    let invitation = remote::enrollment_invite().await?;
    let command = r#"export CODEANY_HOME="$HOME/.codeany"
bin="$CODEANY_HOME/remote/codeany"
if [ ! -x "$bin" ]; then bin=$(command -v codeany || echo /Applications/CodeAny.app/Contents/MacOS/codeany); fi
exec "$bin" service enroll-ssh"#;
    run(server, command, serde_json::to_vec(&invitation)?, SETUP_TIMEOUT).await.map(|s| s.trim().into())
}

/// Best-effort background enrollment of a connected SSH server into the
/// signed-in CodeAny account so other devices can reach it automatically.
fn spawn_auto_share(server: Server) {
    let Some((_, account_device_id)) = remote::account() else { return };
    if !AUTO_SHARED.lock().unwrap().insert((server.id.clone(), account_device_id)) {
        return;
    }
    crate::agl_bridge::runtime().spawn(async move {
        let machine = server.machine();
        if server_of(&machine).is_none_or(|s| !s.same_connection(&server)) {
            return;
        }
        if let Err(err) = enroll_connected_server(&server).await {
            eprintln!("codeany: automatic account enrollment for SSH server '{}' failed: {err:#}", server.name);
        }
    });
}

/// Enroll all currently connected SSH servers into the signed-in account.
pub fn auto_share_connected() {
    let connected_ids: Vec<String> = ENDPOINTS.lock().unwrap().keys().cloned().collect();
    for id in connected_ids {
        if let Some(server) = server_of(&format!("{PREFIX}{id}")) {
            spawn_auto_share(server);
        }
    }
}

/// Enroll this particular SSH server into the signed-in account. Only a
/// single-use invitation crosses SSH, on stdin. The account's device
/// credential always stays with its issuing device.
pub async fn share_with_account(id: &str) -> Result<String> {
    let machine = format!("{PREFIX}{id}");
    let server = server_of(&machine).ok_or_else(removed)?;
    drop(connect(&machine, true).await?);
    if server_of(&machine).is_none_or(|s| !s.same_connection(&server)) {
        bail!("the SSH server changed during setup");
    }
    enroll_connected_server(&server).await
}

// ---- What CodeAny on a device would do --------------------------------------

/// Read the project's branch on the existing SSH backend. A detached checkout
/// reports HEAD; a directory outside a worktree reports no branch.
pub async fn current_branch(machine: &str, project: &Path) -> Result<Option<String>> {
    let backend = crate::agl_bridge::backend(Some(machine));
    let script = r#"git -C "$1" symbolic-ref --quiet --short HEAD || git -C "$1" rev-parse --abbrev-ref HEAD"#;
    let out = backend.call("exec", json!({
        "argv": ["sh", "-c", script, "sh", project],
        "timeout_ms": 5_000,
    })).await?;
    Ok(out["stdout"].as_str()
        .filter(|_| out["exit_code"].as_i64() == Some(0))
        .map(str::trim)
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned))
}

/// The working folder on `machine` of thread `id`, which has no project.
pub async fn thread_dir(machine: &str, id: u64) -> Result<PathBuf> {
    let script = format!("d=\"$HOME/{REMOTE_DIR}/threads/$0\"; mkdir -p \"$d\" && printf %s \"$d\"");
    let backend = crate::agl_bridge::backend(Some(machine));
    let out = backend
        .call("exec", json!({ "argv": ["sh", "-c", script, id.to_string()], "timeout_ms": 10_000 }))
        .await?;
    let dir = out["stdout"].as_str().unwrap_or_default().trim();
    if out["exit_code"].as_i64() != Some(0) || dir.is_empty() {
        bail!("{}", out["stderr"].as_str().unwrap_or("cannot make the thread's folder").trim());
    }
    Ok(PathBuf::from(dir))
}

/// Copy the file at `path` to `machine`, for an agent there; where it is.
pub async fn upload(machine: &str, path: &Path) -> Result<PathBuf> {
    let server = server_of(machine).ok_or_else(removed)?;
    // A name the server's shell reads as one plain word.
    let name: String = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' })
        .collect();
    let name = if name.trim_matches('.').is_empty() { "file".to_string() } else { name };
    let folder = uuid::Uuid::new_v4().simple().to_string();
    let bytes = std::fs::read(path).with_context(|| path.display().to_string())?;
    let receive = format!(
        "sh -c 'umask 077; d=\"$HOME/{REMOTE_DIR}/files/{folder}\"; mkdir -p \"$d\" && cat > \"$d/{name}\" && printf %s \"$d/{name}\"'"
    );
    crate::agl_bridge::spawn(async move {
        let out = run(&server, &receive, bytes, SETUP_TIMEOUT).await?;
        // After whatever a login shell printed first.
        let remote = out.lines().next_back().unwrap_or_default().trim();
        if !remote.ends_with(&name) {
            bail!("the server did not say where it put the file");
        }
        Ok(PathBuf::from(remote))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(host: &str) -> Server {
        Server { id: "t".into(), name: "test".into(), host: host.into(), ..Server::default() }
    }

    #[test]
    fn a_server_cannot_smuggle_options() {
        assert!(server("build").check().is_ok());
        assert!(server("10.0.0.2").check().is_ok());
        assert!(server("-oProxyCommand=evil").check().is_err());
        assert!(server("a b").check().is_err());
        assert!(server("me@host").check().is_err());
        assert!(server("").check().is_err());
        assert!(Server { user: Some("-l".into()), ..server("host") }.check().is_err());
        assert!(Server { port: Some(0), ..server("host") }.check().is_err());
        assert!(Server { auth: Auth::Password, ..server("host") }.check().is_err());
        assert!(Server { auth: Auth::Identity, identity_file: Some(" ".into()), ..server("host") }.check().is_err());
    }

    #[test]
    fn each_way_of_signing_in_has_its_options() {
        let has = |args: &[String], option: &str| args.iter().any(|a| a == option);
        let plain = Server { user: Some("me".into()), port: Some(2222), ..server("host") };
        let (args, env) = options(&plain, false);
        assert!(has(&args, "BatchMode=yes") && has(&args, "StrictHostKeyChecking=accept-new"));
        assert!(args.ends_with(&["-p".to_string(), "2222".to_string()]) && env.is_empty());
        assert_eq!(plain.destination(), "me@host");
        assert_eq!(plain.address(), "me@host:2222");
        // A terminal may ask for a passphrase; a background connection may not.
        assert!(!has(&options(&plain, true).0, "BatchMode=yes"));

        let key = Server { auth: Auth::Identity, identity_file: Some("/keys/id".into()), ..server("host") };
        let (args, _) = options(&key, false);
        assert!(has(&args, "IdentitiesOnly=yes") && has(&args, "/keys/id") && has(&args, "BatchMode=yes"));

        let password = Server { auth: Auth::Password, password: Some("secret".into()), ..server("host") };
        let (args, env) = options(&password, false);
        assert!(has(&args, "BatchMode=no") && has(&args, "PubkeyAuthentication=no") && !has(&args, "BatchMode=yes"));
        assert!(env.iter().any(|(k, v)| k == ASKPASS_SECRET && v == "secret"));
        assert!(env.iter().any(|(k, v)| k == "SSH_ASKPASS_REQUIRE" && v == "force"));
    }

    #[cfg(unix)]
    #[test]
    fn ssh_shell_command_handles_cwd_tilde_bot_and_thread() {
        use std::os::unix::fs::PermissionsExt as _;

        let core_server = Server { core: true, ..server("host") };
        let legacy_server = Server { core: false, ..server("host") };
        let home = std::env::temp_dir().canonicalize().unwrap().join(uuid::Uuid::new_v4().to_string());
        let project = home.join("work/my app's folder");
        std::fs::create_dir_all(&project).unwrap();
        let login_shell = home.join("shell");
        std::fs::write(&login_shell, "#!/bin/sh\npwd\n").unwrap();
        std::fs::set_permissions(&login_shell, std::fs::Permissions::from_mode(0o700)).unwrap();
        let run = |server: &Server, cwd: Option<&Path>, bot: Option<&str>, thread| {
            std::process::Command::new("sh")
                .env("HOME", &home)
                .env("SHELL", &login_shell)
                .args(["-c", &shell_command(server, cwd, bot, thread).unwrap()])
                .output()
                .unwrap()
        };
        let cases = [
            (run(&core_server, Some(&project), Some("bot_123456"), Some(9)), project.clone()),
            (run(&core_server, Some(Path::new("~/work/my app's folder")), None, None), project),
            (run(&core_server, Some(Path::new("~")), None, None), home.clone()),
            (run(&core_server, None, Some("bot_123456"), Some(9)), home.join(".codeany/bots/bot_123456/workspace")),
            (run(&core_server, None, None, Some(42)), home.join(".codeany/threads/42")),
            (run(&legacy_server, None, None, Some(42)), home.join(REMOTE_DIR).join("threads/42")),
        ];
        let missing = run(&core_server, Some(Path::new("~/missing")), None, None);
        std::fs::remove_dir_all(&home).unwrap();

        for (output, dir) in cases {
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim_end(), dir.to_str().unwrap());
        }
        assert!(!missing.status.success());
        assert_eq!(shell_command(&core_server, None, None, None), None);
    }

    #[test]
    fn a_server_is_saved_as_termany_saves_a_connection() {
        let saved: Saved = serde_json::from_str(
            r#"{"servers":[{"id":"a","name":"alisg","host":"47.0.0.1","user":"root"},
                {"id":"b","name":"key","host":"h","port":22,"auth":"identity","identity_file":"~/.ssh/id_ed25519"}]}"#,
        )
        .unwrap();
        assert!(saved.servers[0].auth == Auth::Default && saved.servers[0].address() == "root@47.0.0.1");
        assert!(saved.servers[1].auth == Auth::Identity && saved.servers[1].check().is_ok());
        assert!(!serde_json::to_string(&saved.servers[0]).unwrap().contains("password"));
    }

    #[test]
    fn a_connection_dropped_before_the_sign_in_is_tried_again() {
        assert!(dropped("kex_exchange_identification: Connection closed by remote host\nConnection closed by 47.0.0.1 port 22\n"));
        assert!(dropped("Connection reset by 47.0.0.1 port 22"));
        assert!(!dropped("root@47.0.0.1: Permission denied (publickey,password)."));
        // Closed after signing in: the command may have run.
        assert!(!dropped("Connection to 47.0.0.1 closed by remote host."));

        let mut tries = 0;
        let dropped: anyhow::Error = Dropped("dropped".into()).into();
        assert!((0..5).all(|_| retry_after(&dropped, &mut tries).is_some()));
        assert!(retry_after(&dropped, &mut tries).is_none());
        assert_eq!(dropped.to_string(), "dropped");
        assert!(retry_after(&anyhow!("Permission denied"), &mut 0).is_none());
    }

    #[test]
    fn a_removed_server_is_known_by_where_it_was() {
        let was = Removed { id: "a".into(), host: "47.0.0.1".into(), user: Some("root".into()), port: None, core: false };
        let same = Server { user: Some("root".into()), ..server("47.0.0.1") };
        assert!(was.was(&same) && was.was(&Server { port: Some(22), name: "renamed".into(), ..same.clone() }));
        assert!(!was.was(&Server { port: Some(2222), ..same.clone() }));
        assert!(!was.was(&Server { user: None, ..same.clone() }));
        assert!(!was.was(&Server { user: Some("root".into()), ..server("47.0.0.2") }));
    }

    #[test]
    fn only_published_builds_are_servers() {
        assert_eq!(target_of("Linux x86_64"), Some("linux_x86_64"));
        assert_eq!(target_of("Linux aarch64"), Some("linux_aarch64"));
        assert_eq!(target_of("Darwin arm64"), Some("macos_aarch64"));
        assert_eq!(target_of("Darwin x86_64"), Some("macos_x86_64"));
        assert_eq!(target_of("FreeBSD amd64"), None);
        assert_eq!(target_of(""), None);
    }

    #[test]
    fn setup_output_is_read_past_a_greeting() {
        let info = r#"{"pid":9,"port":40200,"token":"sync","agent":{"port":40123,"token":"agent"}}"#;
        let Ok(Setup::Ready(endpoints)) = parse_setup(&format!("Welcome\nCODEANY_CORE {info}\n")) else { panic!("no endpoints") };
        assert_eq!(endpoints.agent, Endpoint { port: 40123, token: "agent".into() });
        assert_eq!(endpoints.core, Endpoint { port: 40200, token: "sync".into() });
        assert!(matches!(parse_setup("CODEANY_NEED_UPLOAD linux_aarch64\n"), Ok(Setup::NeedUpload(t)) if t == "linux_aarch64"));
        assert!(parse_setup("CODEANY_NEED_UPLOAD ../package").is_err());
        assert!(parse_setup(&format!("CODEANY_CORE {}", info.replace("sync", ""))).is_err());
        assert!(parse_setup("nothing\n").is_err());
    }

    #[test]
    fn validates_server_versions() {
        assert!(is_valid_server_version("0.1.44"));
        assert!(is_valid_server_version("12.34.56"));
        assert!(!is_valid_server_version(""));
        assert!(!is_valid_server_version("0.1"));
        assert!(!is_valid_server_version("v0.1.44"));
        assert!(!is_valid_server_version("0.1.44' ; rm -rf /"));
    }

    #[test]
    fn resolve_core_falls_back_to_latest_index_on_404() {
        use sha2::Digest as _;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let payload = b"fake-server-tarball".to_vec();
            let sha = sha2::Sha256::digest(&payload).iter().map(|b| format!("{b:02x}")).collect::<String>();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let cdn = format!("http://{addr}");
            let index = format!(
                "version 0.1.43\nlinux-x86_64 {cdn}/releases/0.1.43/codeany-server_0.1.43_linux_x86_64.tar.gz {sha}\n"
            );
            let payload_clone = payload.clone();
            let server = tokio::spawn(async move {
                for _ in 0..3 {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let mut req_buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    while !req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = sock.read(&mut tmp).await else { break };
                        if n == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&tmp[..n]);
                    }
                    let req = String::from_utf8_lossy(&req_buf);
                    let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("");
                    let (status, body): (&str, Vec<u8>) = match path {
                        "/releases/server/latest.txt" => ("200 OK", index.as_bytes().to_vec()),
                        "/releases/0.1.43/codeany-server_0.1.43_linux_x86_64.tar.gz" => ("200 OK", payload_clone.clone()),
                        _ => ("404 Not Found", b"not found".to_vec()),
                    };
                    let header = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                }
            });

            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let core = resolve_core(&client, &cdn, "linux_x86_64", "0.1.44").await.unwrap();
            assert_eq!(core.version, "0.1.43");
            let fetched = fetch_core(&client, core.source).await.unwrap();
            assert_eq!(fetched, payload);
            let _ = server.await;
        });
    }

    #[test]
    fn detects_pty_unsupported_across_ipc_errors() {
        let direct: anyhow::Error = PtyUnsupported.into();
        assert!(is_pty_unsupported(&direct));
        let wrapped = direct.context("while opening terminal");
        assert!(is_pty_unsupported(&wrapped));
        let ipc_string = anyhow!("backend.open failed: {PTY_UNSUPPORTED_ERR}");
        assert!(is_pty_unsupported(&ipc_string));
        let old_daemon = anyhow!("not available on a server reached over SSH");
        assert!(is_pty_unsupported(&old_daemon));
        let unrelated = anyhow!("Permission denied");
        assert!(!is_pty_unsupported(&unrelated));
    }

    /// `CODEANY_SSH_TEST_HOST=<host> cargo test live_server -- --ignored --nocapture`
    /// adds that server (`CODEANY_HOME` should be a scratch folder), tests
    /// it, and installs and starts CodeAny on it, as Settings does.
    #[test]
    #[ignore]
    fn live_server_runs_codeany() {
        use futures::executor::block_on;
        let host = std::env::var("CODEANY_SSH_TEST_HOST").expect("CODEANY_SSH_TEST_HOST");
        let server = save(Server { name: "live".into(), host, ..Server::default() }).unwrap();
        let machine = server.machine();
        assert_eq!(name_of(&machine).as_deref(), Some("live"));
        println!("test: {}", block_on(test(server.clone())).unwrap());

        let agents = block_on(crate::agl_bridge::backend(Some(&machine)).detect()).unwrap();
        println!("agents: {:?}", agents.iter().map(|a| (&a.id, a.available)).collect::<Vec<_>>());
        assert!(!agents.is_empty());
        assert!(block_on(crate::agl_bridge::backend(Some(&machine)).home()).unwrap().is_absolute());

        let dir = block_on(thread_dir(&machine, 7)).unwrap();
        assert!(dir.ends_with("threads/7"), "{}", dir.display());

        let file = std::env::temp_dir().join("codeany ssh (1).txt");
        std::fs::write(&file, "hello").unwrap();
        let remote = block_on(upload(&machine, &file)).unwrap();
        assert!(remote.ends_with("codeany_ssh__1_.txt"), "{}", remote.display());
        let cat = crate::exec::run(Some(&machine), &dir, &["cat", &remote.to_string_lossy()], &[]).unwrap();
        assert_eq!(cat.stdout, "hello");

        let threads = block_on(crate::agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE).call("threads.list", json!({}))).unwrap();
        assert!(threads.is_array());

        // Renamed: the connection stays. Pointed elsewhere: it is dropped.
        save(Server { name: "renamed".into(), ..server.clone() }).unwrap();
        assert!(crate::agl_bridge::is_connected(&machine));
        save(Server { port: Some(22), ..server.clone() }).unwrap();
        assert!(crate::agl_bridge::state_of(&machine).is_none());
        assert!(!block_on(crate::agl_bridge::backend(Some(&machine)).detect()).unwrap().is_empty());

        remove(&server.id).unwrap();
        assert!(server_of(&machine).is_none() && crate::agl_bridge::state_of(&machine).is_none());

        // Added again, it is the same machine: what it left behind is its own.
        let other = save(Server { id: String::new(), name: "elsewhere".into(), host: "example.invalid".into(), ..Server::default() }).unwrap();
        assert_ne!(other.id, server.id);
        let back = save(Server { id: String::new(), name: "back".into(), ..server.clone() }).unwrap();
        assert_eq!(back.machine(), machine);
        assert!(!block_on(crate::agl_bridge::backend(Some(&machine)).detect()).unwrap().is_empty());
        remove(&back.id).unwrap();
        remove(&other.id).unwrap();
    }

    /// `CODEANY_SSH_TEST_DEST=user@host cargo test live_test_connection -- --ignored --nocapture`
    /// presses Test connection a few times: every one gets through, also on
    /// a server that drops some connections before the sign-in.
    #[test]
    #[ignore]
    fn live_test_connection_holds_up() {
        let dest = std::env::var("CODEANY_SSH_TEST_DEST").expect("CODEANY_SSH_TEST_DEST");
        let (user, host) = match dest.rsplit_once('@') {
            Some((user, host)) => (Some(user.to_string()), host.to_string()),
            None => (None, dest),
        };
        let server = Server { id: "live".into(), name: "live".into(), host, user, ..Server::default() };
        for round in 1..=6 {
            let started = std::time::Instant::now();
            let system = futures::executor::block_on(test(server.clone())).unwrap();
            println!("test {round}: {system} in {:?}", started.elapsed());
        }
    }

}
