//! Servers reached over SSH.
//!
//! A server needs no CodeAny and no account: it is added in Settings by
//! name, host and how to sign in, like a connection in Termany. CodeAny runs
//! the system `ssh` (so `~/.ssh/config`, jump hosts and agents all apply),
//! installs agl under `~/.codeany/remote` there, starts its daemon, and
//! talks to it over `ssh -W`, a stream to the daemon's loopback port. The
//! daemon keeps running when the connection drops, so a turn under way
//! survives it.
//!
//! A server is the machine `ssh:<id>`. Only agl runs there: threads and
//! workspaces of a server are kept on this machine, not on the server.

use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{LazyLock, Mutex},
    task::{Context, Poll},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf},
    process::{Child, ChildStdin, ChildStdout, Command},
};

use crate::{
    i18n::{t, tf},
    remote,
};

const PREFIX: &str = "ssh:";
/// Where agl and its state live on a server, under its home folder.
const REMOTE_DIR: &str = ".codeany/remote";
const RELEASES: &str = "https://github.com/thinkany-ai/agl/releases/download";
/// Set for the `ssh` CodeAny starts: the password CodeAny, run again by
/// that `ssh` as its askpass program, answers with.
const ASKPASS_SECRET: &str = "CODEANY_SSH_ASKPASS_SECRET";

/// Long enough to download agl on a slow link.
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

static SAVED: LazyLock<Mutex<Saved>> = LazyLock::new(|| {
    let mut saved = std::fs::read_to_string(path())
        .ok()
        .and_then(|text| serde_json::from_str::<Saved>(&text).ok())
        .unwrap_or_default();
    saved.servers.retain(|s| !s.id.is_empty() && s.check().is_ok());
    Mutex::new(saved)
});

fn path() -> PathBuf {
    crate::paths::home().join("ssh.json")
}

fn store(saved: &Saved) -> Result<()> {
    std::fs::create_dir_all(crate::paths::home())?;
    // It may hold passwords: for the user's eyes only.
    agl::config::write_private(&path(), &serde_json::to_vec_pretty(saved)?)
}

pub fn servers() -> Vec<Server> {
    SAVED.lock().unwrap().servers.clone()
}

pub fn server_of(machine: &str) -> Option<Server> {
    let id = machine.strip_prefix(PREFIX)?;
    SAVED.lock().unwrap().servers.iter().find(|s| s.id == id).cloned()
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
    let mut saved = SAVED.lock().unwrap();
    let mut next = saved.clone();
    let reconnect = match next.servers.iter_mut().find(|s| !server.id.is_empty() && s.id == server.id) {
        Some(existing) => {
            let changed = !existing.same_connection(&server);
            *existing = server.clone();
            changed
        }
        None => {
            // One that was here before is the same machine again, and what
            // it left behind is its own once more.
            server.id = match next.removed.iter().position(|r| r.was(&server)) {
                Some(at) => next.removed.remove(at).id,
                None => uuid::Uuid::new_v4().simple().to_string(),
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
        crate::agl_bridge::forget(&server.machine());
    }
    Ok(server)
}

/// Take the server out of Settings. What CodeAny installed on it stays,
/// and so do its workspace and conversations here.
pub fn remove(id: &str) -> Result<()> {
    let mut saved = SAVED.lock().unwrap();
    let mut next = saved.clone();
    if let Some(at) = next.servers.iter().position(|s| s.id == id) {
        let server = next.servers.remove(at);
        next.removed.retain(|r| !r.was(&server));
        next.removed.push(Removed { id: server.id, host: server.host, user: server.user, port: server.port });
        let extra = next.removed.len().saturating_sub(MAX_REMOVED);
        next.removed.drain(..extra);
    }
    store(&next)?;
    *saved = next;
    drop(saved);
    ENDPOINTS.lock().unwrap().remove(id);
    crate::agl_bridge::forget(&format!("{PREFIX}{id}"));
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

/// A shell on server `machine` in `cwd`, for a terminal here: the program,
/// its arguments and its environment.
pub fn shell(machine: &str, cwd: Option<&Path>) -> Option<(String, Vec<String>, Vec<(String, String)>)> {
    let server = server_of(machine)?;
    let (mut args, env) = options(&server, true);
    args.push("-t".into());
    args.push(server.destination());
    if let Some(cwd) = cwd {
        let dir = cwd.to_string_lossy().replace('\'', "'\\''");
        args.push(format!("cd '{dir}'; exec \"$SHELL\" -l"));
    }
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

/// The build of agl for what `uname -sm` says, if one is published.
fn target_of(system: &str) -> Option<&'static str> {
    let mut words = system.split_whitespace();
    match (words.next()?, words.next()?) {
        ("Linux", "x86_64" | "amd64") => Some("linux-x64"),
        ("Linux", "aarch64" | "arm64") => Some("linux-arm64"),
        ("Darwin", "arm64" | "aarch64") => Some("darwin-arm64"),
        ("Darwin", "x86_64") => Some("darwin-x64"),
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

/// Where a server's agl daemon listens, on its loopback.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Endpoint {
    port: u16,
    token: String,
}

/// Each server's daemon as last started, by server id, to reconnect
/// without setting up again.
static ENDPOINTS: LazyLock<Mutex<HashMap<String, Endpoint>>> = LazyLock::new(Default::default);

/// Run by `sh` on the server: install agl when it is missing or older than
/// this CodeAny's, start its daemon, and say where it listens. A server that
/// cannot download agl itself asks for it instead.
fn setup_script() -> String {
    SETUP.replace("__VERSION__", agl::protocol::VERSION).replace("__DIR__", REMOTE_DIR).replace("__RELEASES__", RELEASES)
}

const SETUP: &str = r#"set -eu
umask 077
WANT="__VERSION__"
ROOT="$HOME/__DIR__"
BIN="$ROOT/agl"
export AGL_HOME="$ROOT/home"
mkdir -p "$ROOT"
newer() {
  awk -v a="$1" -v b="$2" 'BEGIN { n = split(a, x, "."); m = split(b, y, "."); if (m > n) n = m
    for (i = 1; i <= n; i++) { if (x[i] + 0 > y[i] + 0) exit 0; if (x[i] + 0 < y[i] + 0) exit 1 } exit 1 }'
}
fetch() {
  if command -v curl >/dev/null 2>&1; then curl -fsSL --retry 2 --connect-timeout 15 --max-time 240 "$1"
  else wget -q -T 20 -O - "$1"; fi
}
sum() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | awk '{print $1}'
  else shasum -a 256 "$1" | awk '{print $1}'; fi
}
have="$("$BIN" --version 2>/dev/null | awk '{print $2}')" || have=""
if [ -z "$have" ] || newer "$WANT" "$have"; then
  case "$(uname -s)" in
    Darwin) os=darwin ;;
    Linux) os=linux ;;
    *) echo "CodeAny cannot run agents on $(uname -s) servers yet" >&2; exit 1 ;;
  esac
  case "$(uname -m)" in
    arm64|aarch64) arch=arm64 ;;
    x86_64|amd64) arch=x64 ;;
    *) echo "CodeAny cannot run agents on $(uname -m) servers yet" >&2; exit 1 ;;
  esac
  target="$os-$arch"
  tmp="$ROOT/.agl.$$"
  trap 'rm -f "$tmp"' EXIT INT TERM
  if [ -f "$ROOT/agl.upload" ]; then
    mv -f "$ROOT/agl.upload" "$tmp"
  else
    url="__RELEASES__/v$WANT/agl-$target"
    want_sum="$(fetch "$url.sha256" 2>/dev/null | awk '{print $1}')" || want_sum=""
    if [ -z "$want_sum" ] || ! fetch "$url" > "$tmp" 2>/dev/null || [ "$(sum "$tmp")" != "$want_sum" ]; then
      echo "CODEANY_NEED_UPLOAD $target"
      exit 0
    fi
  fi
  chmod 755 "$tmp"
  "$tmp" --version >/dev/null 2>&1 || { echo "the agent service does not run on this server" >&2; exit 1; }
  if [ -n "$have" ]; then "$BIN" stop >/dev/null 2>&1 || true; fi
  mv -f "$tmp" "$BIN"
  trap - EXIT INT TERM
fi
"$BIN" start >/dev/null
printf 'CODEANY_ENDPOINT %s\n' "$(cat "$AGL_HOME/daemon.json")"
"#;

enum Setup {
    Ready(Endpoint),
    /// The server could not download agl for this target.
    NeedUpload(String),
}

/// A login shell may print a greeting first: only the marked line counts.
fn parse_setup(output: &str) -> Result<Setup> {
    for line in output.lines() {
        if let Some(info) = line.strip_prefix("CODEANY_ENDPOINT ") {
            let info: Value = serde_json::from_str(info).context("the server's agent service gave no address")?;
            let port = info["port"].as_u64().and_then(|p| u16::try_from(p).ok()).ok_or_else(|| anyhow!("the server's agent service gave no port"))?;
            return Ok(Setup::Ready(Endpoint { port, token: info["token"].as_str().unwrap_or_default().to_string() }));
        }
        if let Some(target) = line.strip_prefix("CODEANY_NEED_UPLOAD ") {
            return Ok(Setup::NeedUpload(target.trim().to_string()));
        }
    }
    bail!(t("the server did not start its agent service"))
}

async fn setup(server: &Server) -> Result<Endpoint> {
    let script = setup_script().into_bytes();
    let target = match parse_setup(&run(server, "sh -s", script.clone(), SETUP_TIMEOUT).await?)? {
        Setup::Ready(endpoint) => return Ok(endpoint),
        Setup::NeedUpload(target) => target,
    };
    // The server does not reach GitHub: download here, copy it over.
    let binary = download(&target).await?;
    let receive = format!("sh -c 'umask 077; mkdir -p \"$HOME/{REMOTE_DIR}\" && cat > \"$HOME/{REMOTE_DIR}/agl.upload\"'");
    run(server, &receive, binary, SETUP_TIMEOUT).await?;
    match parse_setup(&run(server, "sh -s", script, SETUP_TIMEOUT).await?)? {
        Setup::Ready(endpoint) => Ok(endpoint),
        Setup::NeedUpload(_) => bail!(t("the server could not install its agent service")),
    }
}

/// agl for `target`, of this CodeAny's version: downloaded once, checked
/// against the checksum published next to it.
async fn download(target: &str) -> Result<Vec<u8>> {
    use sha2::Digest as _;
    if !["linux-x64", "linux-arm64", "darwin-arm64", "darwin-x64"].contains(&target) {
        bail!("no agent service is published for {target}");
    }
    let version = agl::protocol::VERSION;
    let cache = crate::paths::home().join("ssh").join(format!("agl-{version}-{target}"));
    let url = format!("{RELEASES}/v{version}/agl-{target}");
    let client = reqwest::Client::builder().connect_timeout(Duration::from_secs(20)).timeout(SETUP_TIMEOUT).build()?;
    let get = async |url: &str| client.get(url).send().await?.error_for_status()?.bytes().await;
    let failed = || tf("Neither the server nor this machine could download the agent service ({url})", &[("url", url.clone())]);
    let want = get(&format!("{url}.sha256")).await.with_context(failed)?;
    let want = String::from_utf8_lossy(&want).split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
    let sum = |bytes: &[u8]| sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
    if let Ok(bytes) = std::fs::read(&cache) {
        if sum(&bytes) == want {
            return Ok(bytes);
        }
    }
    let bytes = get(&url).await.with_context(failed)?.to_vec();
    if sum(&bytes) != want {
        bail!("checksum mismatch for {url}");
    }
    if let Some(dir) = cache.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&cache, &bytes);
    Ok(bytes)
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

/// A WebSocket to the daemon at `endpoint` on `server`.
async fn tunnel(server: &Server, endpoint: &Endpoint) -> Result<remote::Ws> {
    let mut tries = 0;
    loop {
        match tunnel_once(server, endpoint).await {
            Err(err) => match retry_after(&err, &mut tries) {
                Some(wait) => tokio::time::sleep(wait).await,
                None => return Err(err),
            },
            ok => return ok,
        }
    }
}

async fn tunnel_once(server: &Server, endpoint: &Endpoint) -> Result<remote::Ws> {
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
    let url = format!("ws://127.0.0.1:{}/ws?token={}", endpoint.port, endpoint.token);
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, tokio_tungstenite::client_async(url, pipe)).await {
        Ok(Ok((ws, _))) => {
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

/// A WebSocket to the agl daemon of `machine`, set up and started as needed.
pub async fn connect(machine: &str) -> Result<remote::Ws> {
    let server = server_of(machine).ok_or_else(removed)?;
    // The daemon as last started, most likely still there.
    let known = ENDPOINTS.lock().unwrap().get(&server.id).cloned();
    if let Some(endpoint) = known {
        if let Ok(ws) = tunnel(&server, &endpoint).await {
            return Ok(ws);
        }
        ENDPOINTS.lock().unwrap().remove(&server.id);
    }
    let endpoint = setup(&server).await?;
    let ws = tunnel(&server, &endpoint).await?;
    ENDPOINTS.lock().unwrap().insert(server.id.clone(), endpoint);
    Ok(ws)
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
        let was = Removed { id: "a".into(), host: "47.0.0.1".into(), user: Some("root".into()), port: None };
        let same = Server { user: Some("root".into()), ..server("47.0.0.1") };
        assert!(was.was(&same) && was.was(&Server { port: Some(22), name: "renamed".into(), ..same.clone() }));
        assert!(!was.was(&Server { port: Some(2222), ..same.clone() }));
        assert!(!was.was(&Server { user: None, ..same.clone() }));
        assert!(!was.was(&Server { user: Some("root".into()), ..server("47.0.0.2") }));
    }

    #[test]
    fn only_published_builds_are_servers() {
        assert_eq!(target_of("Linux x86_64"), Some("linux-x64"));
        assert_eq!(target_of("Linux aarch64"), Some("linux-arm64"));
        assert_eq!(target_of("Darwin arm64"), Some("darwin-arm64"));
        assert_eq!(target_of("FreeBSD amd64"), None);
        assert_eq!(target_of(""), None);
    }

    #[test]
    fn setup_output_is_read_past_a_greeting() {
        let out = "Welcome to Ubuntu\nCODEANY_ENDPOINT {\"pid\":7,\"port\":40123,\"token\":\"abc\",\"version\":\"0.3.24\"}\n";
        let Ok(Setup::Ready(endpoint)) = parse_setup(out) else { panic!("no endpoint") };
        assert_eq!(endpoint, Endpoint { port: 40123, token: "abc".into() });
        assert!(matches!(parse_setup("CODEANY_NEED_UPLOAD linux-x64\n"), Ok(Setup::NeedUpload(t)) if t == "linux-x64"));
        assert!(parse_setup("nothing\n").is_err());
    }

    /// `CODEANY_SSH_TEST_HOST=<host> cargo test live_server -- --ignored --nocapture`
    /// adds that server (`CODEANY_HOME` should be a scratch folder), tests
    /// it, and installs and starts agl on it, as Settings does.
    #[test]
    #[ignore]
    fn live_server_runs_agl() {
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

        // What CodeAny serves on a device is not there, and says so at once.
        let started = std::time::Instant::now();
        assert!(block_on(crate::agl_bridge::backend_for(Some(&machine), crate::sync::SERVICE).call("threads.list", json!({}))).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));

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

    #[test]
    fn setup_script_is_filled_in() {
        let script = setup_script();
        assert!(!script.contains("__"));
        assert!(script.contains(agl::protocol::VERSION));
    }
}
