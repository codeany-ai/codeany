//! The user's other machines: through a nex relay account, and directly to
//! paired devices (see [`crate::peer`]).
//!
//! This CodeAny is one nex device (`nex.json` in its data directory, mode 0600). While
//! signed in it stays online on the relay, so the account's other devices
//! see it and can pair with it end to end; with sharing on it also exposes
//! its agl daemon (`agl`) and its threads (`codeany`), and then the
//! conversation runs on a laptop while the agents run here.
//!
//! Signing in is with a codeany.ai account: every CodeAny signed in to it
//! is a device of one relay account, and those reach each other with no
//! pairing.
//!
//! [`connect`] picks the way to a device: its LAN / tailnet address when it
//! answers there and is not clearly slower than the relay, else the relay —
//! end-to-end encrypted for a paired device, plain otherwise.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow};
use futures::{Sink, SinkExt as _, Stream, StreamExt as _};
use nex::{
    ExposedService, Host, NexClient, Target,
    proto::{DeviceCredential, DeviceInfo},
};
use serde::{Deserialize, Serialize};
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_util::sync::CancellationToken;

use crate::{agl_bridge, peer};
use crate::i18n::{t, tf};

/// The nex service CodeAny exposes its agl daemon under.
pub const SERVICE: &str = "agl";
/// Present while a device shares its agents, even when it only lets paired
/// devices in (and so exposes no plain `agl`).
const HOST_MARKER: &str = "codeany.host";
/// Present on standalone headless server installs (`codeany serve`).
const SERVER_MARKER: &str = "codeany.server";
const APP: &str = "codeany";

/// A WebSocket to a service, however it is carried.
pub trait WsTransport:
    Stream<Item = Result<Message, tungstenite::Error>> + Sink<Message, Error = tungstenite::Error> + Send + Unpin
{
}
impl<T> WsTransport for T where
    T: Stream<Item = Result<Message, tungstenite::Error>> + Sink<Message, Error = tungstenite::Error> + Send + Unpin
{
}
pub type Ws = Box<dyn WsTransport>;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Account {
    server: String,
    credential: DeviceCredential,
    /// Share this machine's agents (superseded by the paired-devices file,
    /// which also covers paired devices while signed out).
    #[serde(default)]
    host: bool,
    /// The account's sign-in (an email), when it came from codeany.ai.
    #[serde(default)]
    account: Option<String>,
}

/// What Settings → Devices shows about this device's account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Status {
    pub server: String,
    pub device_id: String,
    pub account: Option<String>,
    pub host: HostStatus,
}

/// This device's connection to the relay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostStatus {
    Off,
    /// Online through the relay, or reconnecting to it.
    On,
    Failed(String),
}

struct State {
    account: Option<Account>,
    /// Cached `NexClient` for the current `(server, device_id, device_token)`
    /// so repeated relay calls share one `reqwest::Client` connection pool.
    cached_client: Option<(String, String, String, NexClient)>,
    host: HostStatus,
    host_cancel: Option<CancellationToken>,
    /// The task holding (or that last held) the relay connection. The next
    /// one waits for it to end, so two never go online at once.
    host_task: Option<tokio::task::JoinHandle<()>>,
}

static STATE: Mutex<State> = Mutex::new(State {
    account: None,
    cached_client: None,
    host: HostStatus::Off,
    host_cancel: None,
    host_task: None,
});

fn path() -> PathBuf {
    crate::paths::home().join("nex.json")
}

fn save(account: &Account) -> Result<()> {
    peer::write_secret(&path(), account)
}

/// Read the saved account, go online, and listen for paired devices. Call once.
pub fn init() {
    let account = std::fs::read_to_string(path())
        .ok()
        .and_then(|text| serde_json::from_str::<Account>(&text).ok());
    if peer::share().is_none() && account.as_ref().is_some_and(|a| a.host) {
        peer::set_share(true);
    }
    let signed_in = account.is_some();
    STATE.lock().unwrap().account = account;
    peer::start();
    if signed_in {
        start_host();
    }
    // How long the relay takes to each device, now and then.
    agl_bridge::runtime().spawn(async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        loop {
            measure_relay().await;
            tokio::time::sleep(Duration::from_secs(45)).await;
        }
    });
}

/// Sign in to an account no relay knows, or out of it.
#[cfg(test)]
pub(crate) fn set_test_account(signed_in: bool) {
    STATE.lock().unwrap().account = signed_in.then(|| Account {
        server: "http://127.0.0.1:9".into(),
        credential: DeviceCredential {
            account_id: "acc_test".into(),
            device_id: "dev_test".into(),
            device_token: "token".into(),
        },
        host: true,
        account: None,
    });
}

/// Credentials of the signed-in codeany.ai account for calling codeany.ai APIs.
#[derive(Clone, Debug)]
pub struct CloudAuth {
    pub site_url: String,
    pub account_id: String,
    pub device_id: String,
    pub device_token: String,
    pub account_email: Option<String>,
}

/// Signed-in codeany.ai credentials on this device, if any.
pub fn cloud_auth() -> Option<CloudAuth> {
    let state = STATE.lock().unwrap();
    let account = state.account.as_ref()?;
    Some(CloudAuth {
        site_url: site_url(),
        account_id: account.credential.account_id.clone(),
        device_id: account.credential.device_id.clone(),
        device_token: account.credential.device_token.clone(),
        account_email: account.account.clone(),
    })
}

/// This device's link, when signed in.
pub fn status() -> Option<Status> {
    let state = STATE.lock().unwrap();
    let account = state.account.as_ref()?;
    Some(Status {
        server: account.server.clone(),
        device_id: account.credential.device_id.clone(),
        account: account.account.clone(),
        host: state.host.clone(),
    })
}

/// The relay and this device's id, when signed in.
pub fn account() -> Option<(String, String)> {
    let state = STATE.lock().unwrap();
    state
        .account
        .as_ref()
        .map(|a| (a.server.clone(), a.credential.device_id.clone()))
}

pub fn client() -> Result<NexClient, String> {
    let mut state = STATE.lock().unwrap();
    let account = state
        .account
        .as_ref()
        .ok_or_else(|| t("this CodeAny is not signed in (Settings → Cloud account)").to_string())?;
    let key = (
        account.server.as_str(),
        account.credential.device_id.as_str(),
        account.credential.device_token.as_str(),
    );
    if let Some((s, id, tok, client)) = &state.cached_client
        && (s.as_str(), id.as_str(), tok.as_str()) == key
    {
        return Ok(client.clone());
    }
    let client = NexClient::new(&account.server, account.credential.clone())
        .map_err(|e| format!("{e:#}"))?;
    state.cached_client = Some((
        account.server.clone(),
        account.credential.device_id.clone(),
        account.credential.device_token.clone(),
        client.clone(),
    ));
    Ok(client)
}

/// A nex error as the person can act on it.
pub fn describe_error(err: &anyhow::Error) -> String {
    if let Some(api) = err.downcast_ref::<nex::ApiError>() {
        return match api.status {
            401 => t("this device was signed out of the account; sign in again in Settings → Cloud account").into(),
            404 => t("the machine is offline").into(),
            409 => t("two devices share that name").into(),
            _ => format!("{api}"),
        };
    }
    if let Some(tungstenite::Error::Http(resp)) = err.downcast_ref::<tungstenite::Error>() {
        return match resp.status().as_u16() {
            404 => t("the machine is offline").into(),
            502 => t("the machine's CodeAny is not sharing its agents, or only accepts end-to-end encrypted devices").into(),
            code => tf("the relay refused the stream ({code})", &[("code", code.to_string())]),
        };
    }
    format!("{err:#}")
}

/// The computer's own name.
pub fn device_name() -> String {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(read_device_name).clone()
}

fn read_device_name() -> String {
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("scutil").args(["--get", "ComputerName"]).output() {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !name.is_empty() {
            return name;
        }
    }
    crate::command("hostname")
        .output()
        .ok()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "codeany".into())
}

// The desktop gets names from the core's snapshot. Rendering a window
// must never initialize a second copy of the pairing/relay state.
static CLIENT_NAMES: LazyLock<Mutex<(String, Option<String>, HashMap<String, String>)>> =
    LazyLock::new(Default::default);

pub fn update_client_names(name: String, hosts: &[Device]) {
    let self_id = hosts
        .iter()
        .find(|d| d.is_self && d.id != SELF_ID)
        .map(|d| d.id.clone());
    *CLIENT_NAMES.lock().unwrap() = (
        name,
        self_id,
        hosts.iter().map(|d| (d.id.clone(), d.name.clone())).collect(),
    );
}

/// This device's own ID when known (nex device id, or `peer:<pk>`).
pub fn self_device_id() -> Option<String> {
    if crate::desktop_core::is_client() {
        return CLIENT_NAMES.lock().unwrap().1.clone();
    }
    if let Some((_, id)) = account() {
        return Some(id);
    }
    let pk = peer::public_key();
    (!pk.is_empty()).then(|| peer::peer_id(&pk))
}

/// All candidate identifiers another machine may know this device by
/// (nex device id, peer id, and display name), for cross-device callbacks.
pub fn self_identities() -> Vec<String> {
    let mut ids = Vec::new();
    if let Some((_, id)) = account()
        && !id.is_empty()
    {
        ids.push(id);
    }
    let pk = peer::public_key();
    if !pk.is_empty() {
        let pid = peer::peer_id(&pk);
        if !ids.contains(&pid) {
            ids.push(pid);
        }
    }
    let name = this_name();
    if !name.is_empty() && !ids.contains(&name) {
        ids.push(name);
    }
    ids
}

/// Whether `id` identifies this device itself.
pub fn is_self_id(id: &str) -> bool {
    if id == SELF_ID {
        return true;
    }
    if crate::desktop_core::is_client() {
        return CLIENT_NAMES.lock().unwrap().1.as_deref() == Some(id);
    }
    if account().is_some_and(|(_, own)| own == id) {
        return true;
    }
    let pk = peer::public_key();
    !pk.is_empty() && peer::peer_id(&pk) == id
}

/// This device's name as the others see it.
pub fn this_name() -> String {
    if crate::desktop_core::is_client() {
        let names = CLIENT_NAMES.lock().unwrap();
        return if names.0.is_empty() { device_name() } else { names.0.clone() };
    }
    if account().is_some() {
        if let Some(me) = DEVICES.lock().unwrap().iter().find(|d| d.is_self) {
            return me.name.clone();
        }
    }
    peer::saved_name().unwrap_or_else(device_name)
}

/// A device's name, for messages.
pub fn name_of(id: &str) -> String {
    if crate::desktop_core::is_client() {
        return CLIENT_NAMES.lock().unwrap().2.get(id).cloned().unwrap_or_else(|| id.to_string());
    }
    if crate::ssh::is_ssh(id) {
        return crate::ssh::name_of(id).unwrap_or_else(|| id.to_string());
    }
    if let Some(device) = DEVICES.lock().unwrap().iter().find(|d| d.id == id) {
        return device.name.clone();
    }
    peer::peers()
        .into_iter()
        .find(|p| p.is(id))
        .map(|p| p.display_name())
        .unwrap_or_else(|| id.to_string())
}

fn link(server: String, credential: DeviceCredential, account: Option<String>, host: bool) -> Result<()> {
    stop_host();
    let account = Account {
        server: server.trim().trim_end_matches('/').to_string(),
        credential,
        host,
        account,
    };
    save(&account)?;
    STATE.lock().unwrap().account = Some(account);
    peer::reset_tickets();
    if host {
        peer::set_share(true);
    }
    start_host();
    crate::ssh::auto_share_connected();
    Ok(())
}

/// Register this machine using a pairing code. A running core takes over
/// the account immediately; an offline install records it for first start.
pub async fn join(server: &str, code: &str, online: bool) -> Result<String> {
    let name = device_name();
    let credential = NexClient::claim(server, code.trim(), &name, Some(APP)).await?;
    let id = credential.device_id.clone();
    if online {
        link(server.to_string(), credential, None, true)?;
    } else {
        save(&Account {
            server: server.trim().trim_end_matches('/').to_string(),
            credential,
            host: true,
            account: None,
        })?;
    }
    Ok(format!("linked as {name} ({id})"))
}

/// Details a new device needs to join the current relay account. The relay
/// accepts the code once and assigns the new device its own credential.
#[derive(Clone, Serialize, Deserialize)]
pub struct EnrollmentInvite {
    pub server: String,
    pub account_id: String,
    pub code: String,
    pub expires_at: i64,
}

pub async fn enrollment_invite() -> Result<EnrollmentInvite> {
    let client = client().map_err(|err| anyhow!(err))?;
    let server = client.server();
    anyhow::ensure!(
        server.username().is_empty() && server.password().is_none()
            && server.query().is_none() && server.fragment().is_none(),
        "a relay invitation needs a base URL without credentials, query, or fragment"
    );
    let invitation = client.create_pairing_code().await?;
    let state = STATE.lock().unwrap();
    if state.account.as_ref().is_none_or(|a| a.credential.device_id != client.device_id()) {
        anyhow::bail!("the signed-in device changed while creating the invitation");
    }
    Ok(EnrollmentInvite {
        server: server.as_str().into(),
        account_id: client.credential().account_id.clone(),
        code: invitation.code,
        expires_at: invitation.expires_at,
    })
}

/// Return an existing enrollment, or an error if this host would need to
/// switch accounts or override an explicit sharing preference.
fn existing_enrollment<'a>(
    current: Option<&'a Account>,
    server: &str,
    account_id: &str,
) -> Result<Option<&'a Account>> {
    if peer::share() == Some(false) || peer::strict() {
        anyhow::bail!("this server's sharing settings do not allow access by account devices");
    }
    if current.is_some_and(|a| a.server.trim_end_matches('/') != server.trim_end_matches('/')
        || a.credential.account_id != account_id) {
        anyhow::bail!("this server is already linked to another account");
    }
    Ok(current)
}

fn recheck_enrollment(state: &State, server: &str, account_id: &str, previous: Option<&Account>) -> Result<()> {
    let current = existing_enrollment(state.account.as_ref(), server, account_id)?;
    if current.map(|a| &a.credential.device_id) != previous.map(|a| &a.credential.device_id) {
        anyhow::bail!("the signed-in device changed while enrolling");
    }
    Ok(())
}

/// The server installer calls this via authenticated localhost IPC. Serialize
/// two simultaneous invitations, and recheck after the remote claim so a
/// concurrent sign-in or preference change wins.
pub async fn enroll(server: &str, account_id: &str, code: &str) -> Result<String> {
    static ENROLL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = ENROLL.lock().await;
    let previous = {
        let state = STATE.lock().unwrap();
        existing_enrollment(state.account.as_ref(), server, account_id)?.cloned()
    };
    if let Some(previous) = &previous {
        let client = NexClient::new(&previous.server, previous.credential.clone())?;
        match client.whoami().await {
            Ok(me) => {
                anyhow::ensure!(me.account_id == account_id && me.device_id == previous.credential.device_id,
                    "the relay identity differs from the credentials saved on this server");
                let restart = {
                    let state = STATE.lock().unwrap();
                    recheck_enrollment(&state, server, account_id, Some(previous))?;
                    peer::enable_sharing_if_unset()? || state.host != HostStatus::On
                };
                if restart {
                    restart_host();
                }
                return Ok(me.device_id);
            }
            // A fresh invitation can rejoin a device explicitly removed from
            // this account. Leave the saved identity alone on network errors.
            Err(err) if err.downcast_ref::<nex::ApiError>().is_some_and(|e| e.status == 401) => {}
            Err(err) => return Err(err),
        }
    }
    let credential = match NexClient::claim(server, code, &device_name(), Some(APP)).await {
        Err(err) if err.downcast_ref::<nex::ApiError>().is_some_and(|e| e.status == 404) => {
            anyhow::bail!(t("The invitation is invalid, used, or expired. Generate a new command in Settings → Devices."));
        }
        result => result?,
    };
    let id = credential.device_id.clone();
    let install = || -> Result<()> {
        if credential.account_id != account_id {
            anyhow::bail!("the invitation belongs to another account");
        }
        let mut state = STATE.lock().unwrap();
        recheck_enrollment(&state, server, account_id, previous.as_ref())?;
        let account = Account {
            server: server.trim_end_matches('/').into(), credential: credential.clone(),
            host: true, account: None,
        };
        save(&account)?;
        state.account = Some(account);
        Ok(())
    };
    if let Err(err) = install() {
        if let Ok(client) = NexClient::new(server, credential) {
            let _ = client.revoke(&id).await;
        }
        return Err(err);
    }
    let sharing = peer::enable_sharing_if_unset();
    peer::reset_tickets();
    start_host();
    sharing?;
    Ok(id)
}

/// Rename a device: this one everywhere (on the relay too), any other one on
/// this machine only. An empty name restores another device's own.
pub async fn rename(device_id: String, name: String) -> Result<()> {
    let name = name.trim().to_string();
    let is_self = account().is_some_and(|(_, id)| id == device_id) || device_id == SELF_ID;
    if !is_self {
        peer::rename(&device_id, &name);
        refresh_cache_names();
        return Ok(());
    }
    if name.is_empty() {
        return Ok(());
    }
    peer::set_saved_name(&name);
    if let Ok(client) = client() {
        let id = client.device_id().to_string();
        let relay_name = name.clone();
        agl_bridge::spawn(async move { client.rename(&id, &relay_name).await }).await?;
    }
    if let Some(me) = DEVICES.lock().unwrap().iter_mut().find(|d| d.is_self) {
        me.name = name;
    }
    Ok(())
}

/// Create a new account on a relay (needs its admin key), with this
/// machine as its first device.
pub async fn create_account(server: String, admin_key: String) -> Result<()> {
    let credential = agl_bridge::spawn({
        let server = server.clone();
        async move {
            let name = device_name();
            let key = Some(admin_key.trim()).filter(|k| !k.is_empty());
            NexClient::bootstrap(&server, &name, &name, Some(APP), key).await
        }
    })
    .await?;
    link(server, credential, None, true)
}

/// Forget the account here, revoking this device on the relay first.
/// Paired devices stay paired and keep working directly.
pub async fn sign_out() -> Result<()> {
    stop_host();
    if let Ok(client) = client() {
        let id = client.device_id().to_string();
        let _ = agl_bridge::spawn(async move { client.revoke(&id).await }).await;
    }
    {
        let mut state = STATE.lock().unwrap();
        state.account = None;
        state.cached_client = None;
    }
    let _ = std::fs::remove_file(path());
    peer::reset_tickets();
    DIRECT_CAPABLE.lock().unwrap().clear();
    DEVICES.lock().unwrap().retain(|d| !d.via_account || d.peer.is_some());
    Ok(())
}

/// Remove a device from the account.
pub async fn revoke(device_id: String) -> Result<()> {
    let client = client().map_err(|e| anyhow!(e))?;
    let id = device_id.clone();
    agl_bridge::spawn(async move { client.revoke(&id).await }).await?;
    peer::forget_server(&device_id);
    Ok(())
}

// ---- Sharing ------------------------------------------------------------

/// Whether this machine lets its other devices run agents and read threads.
pub fn hosting() -> bool {
    peer::share().unwrap_or(true)
}

/// Turn sharing this machine's agents on or off, and remember it.
pub fn set_hosting(on: bool) -> Result<()> {
    peer::set_share(on);
    {
        let mut state = STATE.lock().unwrap();
        if let Some(account) = state.account.as_mut() {
            account.host = on;
            save(account)?;
        }
    }
    restart_host();
    Ok(())
}

/// Bring what the relay sees in line with the settings: sharing, strict,
/// the paired-device port.
pub fn restart_host() {
    if account().is_some() {
        start_host();
    }
}

/// Stop sharing this machine, as `codeany serve` ends.
pub fn stop_hosting() {
    stop_host();
}

fn stop_host() {
    let mut state = STATE.lock().unwrap();
    if let Some(cancel) = state.host_cancel.take() {
        cancel.cancel();
    }
    state.host = HostStatus::Off;
}

/// The relay service that tells the account's devices which paired key
/// this one holds, so a device paired by code and seen through the account
/// shows as one.
fn identity_service() -> String {
    format!("codeany.id.{}", peer::peer_id(&peer::public_key()).trim_start_matches("peer:"))
}

async fn services() -> Result<Vec<ExposedService>> {
    let mut out = vec![
        ExposedService::echo(),
        ExposedService { name: identity_service(), target: Target::Echo },
    ];
    if crate::is_server_mode() {
        out.push(ExposedService { name: SERVER_MARKER.into(), target: Target::Echo });
    }
    if let Some(port) = peer::port() {
        out.push(ExposedService::tcp(peer::E2E_SERVICE, &format!("127.0.0.1:{port}"))?);
        // The account's devices may come straight over the LAN or tailnet.
        if !peer::strict() {
            out.push(ExposedService { name: peer::DIRECT_SERVICE.into(), target: Target::Echo });
        }
    }
    if hosting() {
        out.push(ExposedService { name: HOST_MARKER.into(), target: Target::Echo });
        if !peer::strict() {
            let endpoint = agl_bridge::local_endpoint().await?;
            out.push(ExposedService::ws(SERVICE, &endpoint.url())?);
            out.push(ExposedService::ws(crate::sync::SERVICE, &crate::sync::server_url().await?)?);
            out.push(ExposedService::ws(crate::pty_host::SERVICE, &crate::pty_host::server_url().await?)?);
            out.push(ExposedService::ws(crate::browser_host::SERVICE, &crate::browser_host::server_url().await?)?);
        }
    }
    Ok(out)
}

/// The relay lets one connection per device stay online and closes the
/// older one with this. `nex` reports it as final.
const REPLACED: &str = "another process went online with this device's credential";
/// How long to wait before going online again after being replaced. Past
/// these, another process really is using this device's credential.
const REPLACED_RETRIES: [Duration; 3] = [Duration::from_secs(2), Duration::from_secs(8), Duration::from_secs(30)];

fn start_host() {
    stop_host();
    let client = match client() {
        Ok(client) => client,
        Err(err) => {
            STATE.lock().unwrap().host = HostStatus::Failed(err);
            return;
        }
    };
    let cancel = CancellationToken::new();
    let mut state = STATE.lock().unwrap();
    state.host = HostStatus::On;
    state.host_cancel = Some(cancel.clone());
    let previous = state.host_task.take();
    state.host_task = Some(agl_bridge::runtime().spawn(async move {
        // A connection that is being stopped must be gone first: were it to
        // reach the relay after this one, the relay would keep it and close
        // this one as replaced, and then it would hang up, leaving no one.
        if let Some(previous) = previous {
            let _ = previous.await;
        }
        let mut replaced = 0;
        loop {
            let started = Instant::now();
            let result = tokio::select! {
                _ = cancel.cancelled() => return,
                result = async {
                    let services = services().await?;
                    Host::new(client.clone(), services).run(cancel.clone()).await
                } => result,
            };
            let Err(err) = result else { return };
            if cancel.is_cancelled() {
                return;
            }
            let message = format!("{err:#}");
            eprintln!("codeany: the relay connection stopped: {message}");
            if message.contains(REPLACED) {
                if started.elapsed() > Duration::from_secs(120) {
                    replaced = 0;
                }
                if let Some(wait) = REPLACED_RETRIES.get(replaced) {
                    replaced += 1;
                    tokio::select! {
                        _ = cancel.cancelled() => return,
                        _ = tokio::time::sleep(*wait) => continue,
                    }
                }
            }
            let mut state = STATE.lock().unwrap();
            if !cancel.is_cancelled() {
                state.host = HostStatus::Failed(message);
                state.host_cancel = None;
            }
            return;
        }
    }));
}

// ---- Devices --------------------------------------------------------------

/// The id this device has in [`devices`] while signed out.
pub const SELF_ID: &str = "self";

/// One of the user's devices, however it is reached.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Device {
    /// The nex device id, or `peer:…` for a device paired only.
    pub id: String,
    pub name: String,
    pub app: Option<String>,
    pub is_self: bool,
    /// In the account (it may also be paired).
    pub via_account: bool,
    /// Online on the relay.
    pub account_online: bool,
    /// Shares its agents.
    pub shares: bool,
    /// Paired, or waiting for it to verify us.
    pub peer: Option<peer::Peer>,
    /// Shares, but only with paired devices, and we are not one.
    pub requires_pairing: bool,
    pub direct: Option<peer::DirectStatus>,
    /// Round trip through the relay, like a ping.
    pub relay_rtt: Option<u32>,
    pub last_seen_at: Option<i64>,
    /// A server reached over SSH (see [`crate::ssh`]), not a CodeAny.
    pub ssh: bool,
    /// The CodeAny version reported by `machine.info`, when known.
    #[serde(default)]
    pub version: Option<String>,
    /// Whether this device is a standalone server that supports `core.update`.
    #[serde(default)]
    pub self_update: bool,
    /// Whether this device is a standalone headless CodeAny server (connected via script).
    #[serde(default)]
    pub server: bool,
}

impl Device {
    pub fn paired(&self) -> bool {
        self.peer.as_ref().is_some_and(|p| !p.pending)
    }

    pub fn pending(&self) -> bool {
        self.peer.as_ref().is_some_and(|p| p.pending)
    }

    /// Answers over the LAN or tailnet: paired, or as a device of the account.
    pub fn direct_ok(&self) -> bool {
        !self.pending() && self.direct.as_ref().is_some_and(|d| d.rtt_ms.is_some())
    }

    /// Whether connections to it go directly, not through the relay.
    pub fn uses_direct(&self) -> bool {
        self.direct_ok()
            && direct_wins(
                self.direct.as_ref().and_then(|d| d.rtt_ms),
                self.relay_rtt.filter(|_| self.account_online),
            )
    }

    /// Reachable some way right now.
    pub fn online(&self) -> bool {
        self.is_self || self.ssh || self.account_online || self.direct_ok()
    }

    /// Can run conversations for this one now.
    pub fn usable(&self) -> bool {
        // A server shows whether it answers when it is used.
        if self.ssh {
            return true;
        }
        !self.is_self
            && self.shares
            && !self.requires_pairing
            && ((self.account_online && (self.paired() || self.via_account)) || self.direct_ok())
    }
}

static DEVICES: Mutex<Vec<Device>> = Mutex::new(Vec::new());
static RELAY_RTT: LazyLock<Mutex<HashMap<String, (u32, Instant)>>> = LazyLock::new(Default::default);
/// Account devices that are online, hand out tickets for a direct
/// connection, and are not paired (those have a direct way of their own).
static DIRECT_CAPABLE: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
/// A measurement older than this says nothing about the relay now.
const RTT_FRESH: Duration = Duration::from_secs(180);

/// The last round trip through the relay to a device, while it is fresh.
pub fn relay_rtt(device: &str) -> Option<u32> {
    RELAY_RTT
        .lock()
        .unwrap()
        .get(device)
        .filter(|(_, at)| at.elapsed() < RTT_FRESH)
        .map(|(ms, _)| *ms)
}

/// Which way to a device that answers both ways: the direct one, unless it
/// takes more than twice as long as the relay (as Termany picks). Direct
/// wins ties and near-ties: it also spares the relay's limits and bandwidth,
/// and two measurements a moment apart differ by more than that.
pub fn direct_wins(direct_ms: Option<u32>, relay_ms: Option<u32>) -> bool {
    match (direct_ms, relay_ms) {
        (Some(direct), Some(relay)) => direct <= relay.saturating_mul(2),
        (Some(_), None) => true,
        (None, _) => false,
    }
}

fn direct_capable(info: &DeviceInfo, peers: &[peer::Peer]) -> bool {
    !info.is_self
        && info.online
        && has_service(info, peer::DIRECT_SERVICE)
        && !peers.iter().any(|p| !p.pending && p.nex_device_id.as_deref() == Some(info.id.as_str()))
}

/// The devices as last listed.
pub fn cached_devices() -> Vec<Device> {
    DEVICES.lock().unwrap().clone()
}

fn refresh_cache_names() {
    let peers = peer::peers();
    for device in DEVICES.lock().unwrap().iter_mut().filter(|d| !d.is_self) {
        if let Some(p) = peers.iter().find(|p| p.is(&device.id)) {
            device.name = p.display_name();
        } else if let Some(alias) = peer::alias(&device.id) {
            device.name = alias;
        }
    }
}

fn has_service(info: &DeviceInfo, name: &str) -> bool {
    info.services.iter().any(|s| s.name == name)
}

/// Every device once: the account's, and the paired ones, merged.
pub async fn devices() -> Result<Vec<Device>> {
    let relay = match client() {
        Ok(client) => Some(agl_bridge::spawn(async move { client.devices().await }).await),
        Err(_) => None,
    };
    let peers = peer::peers();
    let relay_failed = matches!(relay, Some(Err(_)));
    let mut out = Vec::new();
    let mut matched = HashSet::new();
    match relay {
        Some(Ok(list)) => {
            *DIRECT_CAPABLE.lock().unwrap() =
                list.iter().filter(|d| direct_capable(d, &peers)).map(|d| d.id.clone()).collect();
            for info in list {
                let peer = peers
                    .iter()
                    .find(|p| {
                        p.nex_device_id.as_deref() == Some(info.id.as_str())
                            || has_service(&info, &format!("codeany.id.{}", p.id().trim_start_matches("peer:")))
                    })
                    .cloned();
                if let Some(p) = &peer {
                    matched.insert(p.public_key.clone());
                    if !info.is_self {
                        peer::link_nex(&p.public_key, &info.id);
                    }
                }
                let paired = peer.as_ref().is_some_and(|p| !p.pending);
                let shares = has_service(&info, SERVICE) || has_service(&info, HOST_MARKER);
                // A paired device answers by its key, any other by its ticket.
                let direct = match &peer {
                    Some(p) => peer::direct_status(&p.public_key),
                    None => peer::direct_status(&info.id),
                };
                let name = if info.is_self {
                    info.name.clone()
                } else {
                    peer.as_ref()
                        .and_then(|p| p.alias.clone())
                        .or_else(|| peer::alias(&info.id))
                        .unwrap_or_else(|| info.name.clone())
                };
                let (version, self_update) = if info.is_self {
                    (Some(env!("CARGO_PKG_VERSION").into()), crate::server_updater::can_self_update())
                } else {
                    crate::sync::device_meta(&info.id).unwrap_or((None, false))
                };
                let server = if info.is_self {
                    crate::is_server_mode()
                } else if has_service(&info, SERVER_MARKER) || self_update {
                    peer::mark_server(&info.id);
                    true
                } else if info.online && version.is_some() {
                    peer::forget_server(&info.id);
                    false
                } else {
                    peer::is_known_server(&info.id)
                };
                out.push(Device {
                    requires_pairing: info.online && shares && !has_service(&info, SERVICE) && !paired && !info.is_self,
                    direct,
                    relay_rtt: relay_rtt(&info.id),
                    id: info.id.clone(),
                    name,
                    app: info.app.clone(),
                    is_self: info.is_self,
                    via_account: true,
                    account_online: info.online,
                    shares: if info.is_self { hosting() } else { shares },
                    peer,
                    last_seen_at: info.last_seen_at,
                    ssh: false,
                    version,
                    self_update,
                    server,
                });
            }
        }
        Some(Err(err)) if peers.is_empty() => return Err(err),
        _ => {}
    }
    if !out.iter().any(|d| d.is_self) {
        out.push(Device {
            id: account().map(|(_, id)| id).unwrap_or_else(|| SELF_ID.into()),
            name: this_name(),
            app: Some(APP.into()),
            is_self: true,
            via_account: false,
            account_online: false,
            shares: hosting(),
            peer: None,
            requires_pairing: false,
            direct: None,
            relay_rtt: None,
            last_seen_at: None,
            ssh: false,
            version: Some(env!("CARGO_PKG_VERSION").into()),
            self_update: crate::server_updater::can_self_update(),
            server: crate::is_server_mode(),
        });
    }
    let previous = DEVICES.lock().unwrap().clone();
    for p in peers.into_iter().filter(|p| !matched.contains(&p.public_key)) {
        let direct = peer::direct_status(&p.public_key);
        let id = fallback_peer_id(&p, relay_failed, &previous, &out);
        let (version, self_update) = crate::sync::device_meta(&id).unwrap_or((None, false));
        let server = if self_update {
            peer::mark_server(&id);
            true
        } else if version.is_some() {
            peer::forget_server(&id);
            false
        } else {
            peer::is_known_server(&id)
        };
        out.push(Device {
            id,
            name: p.display_name(),
            app: Some(APP.into()),
            is_self: false,
            via_account: false,
            account_online: false,
            shares: direct.as_ref().is_some_and(|d| d.share),
            requires_pairing: false,
            direct,
            relay_rtt: None,
            last_seen_at: None,
            ssh: false,
            peer: Some(p),
            version,
            self_update,
            server,
        });
    }
    *DEVICES.lock().unwrap() = out.clone();
    Ok(out)
}

/// Choose the route id for a paired peer that did not match a relay device in
/// this refresh. On a transient relay error, preserve the peer's previously
/// used route id (or linked `nex_device_id` on cold start) so its workspaces
/// and mirrored threads do not flip between `dev_…` and `peer:…`.
fn fallback_peer_id(
    peer: &peer::Peer,
    relay_failed: bool,
    previous: &[Device],
    existing: &[Device],
) -> String {
    if relay_failed {
        if let Some(prev) = previous.iter().find(|d| {
            d.peer.as_ref().is_some_and(|p| p.public_key == peer.public_key)
                && !existing.iter().any(|e| e.id == d.id)
        }) {
            return prev.id.clone();
        }
        if !peer.pending
            && let Some(nex_id) = peer.nex_device_id.as_deref()
            && !existing.iter().any(|e| e.id == nex_id)
        {
            return nex_id.to_string();
        }
    }
    peer.id()
}

/// Round trip through the relay to every online device, like a ping.
async fn measure_relay() {
    let Ok(client) = client() else { return };
    let Ok(list) = client.devices().await else { return };
    let peers = peer::peers();
    let direct: Vec<String> = list.iter().filter(|d| direct_capable(d, &peers)).map(|d| d.id.clone()).collect();
    *DIRECT_CAPABLE.lock().unwrap() = direct.iter().cloned().collect();
    let probes = list
        .into_iter()
        .filter(|d| !d.is_self && d.online && has_service(d, "echo"))
        .map(|d| {
            let client = client.clone();
            async move {
                let probe = async {
                    let mut ws = client.connect(&d.id, "echo").await?;
                    let started = Instant::now();
                    ws.send(Message::Text("ping".into())).await?;
                    while let Some(msg) = ws.next().await {
                        if matches!(msg?, Message::Text(_)) {
                            let _ = ws.close(None).await;
                            return anyhow::Ok(started.elapsed().as_millis() as u32);
                        }
                    }
                    Err(anyhow!("closed"))
                };
                match tokio::time::timeout(Duration::from_secs(8), probe).await {
                    Ok(Ok(ms)) => Some((d.id, ms.max(1))),
                    _ => None,
                }
            }
        });
    // Both ways to every device at once: which one a connection takes
    // follows from the two.
    let (results, ()) = tokio::join!(futures::future::join_all(probes), peer::measure_account(direct));
    let mut rtts = RELAY_RTT.lock().unwrap();
    for (id, ms) in results.into_iter().flatten() {
        rtts.insert(id, (ms, Instant::now()));
    }
}

/// Measure every way to every device now.
pub async fn remeasure() -> Result<()> {
    agl_bridge::spawn(async {
        tokio::join!(peer::remeasure(), measure_relay());
        Ok(())
    })
    .await
}

/// A WebSocket to `service` on `device`, over the faster way that works:
/// its LAN / tailnet address, or the relay (end-to-end encrypted when
/// paired, plain otherwise).
pub async fn connect(device: &str, service: &str) -> Result<Ws> {
    if crate::ssh::is_ssh(device) {
        // agl, and CodeAny's codeany service where it runs on the server.
        return match service {
            SERVICE => crate::ssh::connect(device, false).await,
            crate::sync::SERVICE => crate::ssh::connect(device, true).await,
            crate::pty_host::SERVICE => crate::ssh::connect_pty(device).await,
            crate::browser_host::SERVICE => crate::ssh::connect_browser(device).await,
            _ => anyhow::bail!(t("not available on a server reached over SSH")),
        };
    }
    if let Some(p) = peer::find(device) {
        let (ws, _) = peer::connect(&p, service).await?;
        return Ok(ws);
    }
    if peer::is_peer_id(device) {
        anyhow::bail!(t("that device is no longer connected to this one"));
    }
    let client = client().map_err(|e| anyhow!(e))?;
    if DIRECT_CAPABLE.lock().unwrap().contains(device) && peer::account_direct_due(device) {
        let measured = peer::direct_status(device).and_then(|s| s.rtt_ms);
        // Not measured yet counts as worth a try: on one network it is the
        // faster way by far.
        if measured.is_none() || direct_wins(measured, relay_rtt(device)) {
            // Never long enough for falling back to the relay to feel like a hang.
            let direct = tokio::time::timeout(Duration::from_secs(4), peer::connect_account(device, service));
            if let Ok(Ok(ws)) = direct.await {
                return Ok(ws);
            }
        }
    }
    let ws = client.connect(device, service).await.map_err(|e| {
        let requires = DEVICES.lock().unwrap().iter().any(|d| d.id == device && d.requires_pairing);
        if requires {
            anyhow!(t("that machine only accepts end-to-end encrypted devices; turn it on in Settings → Devices"))
        } else {
            anyhow!(describe_error(&e))
        }
    })?;
    Ok(Box::new(ws))
}

/// `codeany link <server> <code>`: link this machine to the account, for
/// `codeany serve` ([`crate::serve`]) to share it.
pub fn serve_cli(args: &[String]) -> i32 {
    let [command, server, code] = args else {
        eprintln!("usage: codeany link <relay url> <pairing code>");
        return 2;
    };
    if command != "link" { return 2; }
    let result = match crate::serve::lock() {
        Ok(_lock) => agl_bridge::runtime().block_on(join(server, code, false)),
        Err(_) => crate::device_cli::desktop_call("devices.join", serde_json::json!({ "server": server, "code": code }))
            .and_then(|value| Ok(serde_json::from_value(value)?)),
    };
    match result {
        Ok(message) => { println!("{message}"); 0 }
        Err(err) => { eprintln!("codeany: {}", describe_error(&err)); 1 }
    }
}

// ---- "Sign in with codeany.ai" ------------------------------------------
//
// The same OAuth-style loopback sign-in Termany uses: codeany.ai's
// /connect/codeany page only sends its link code back to a loopback callback
// (`http://127.0.0.1:PORT/api/nex/login/callback`), so CodeAny serves that
// callback itself for the few minutes a sign-in takes, then trades code +
// state for a device credential in the user's account at POST
// /api/nex/exchange. The code is useless without the state, which never
// leaves this process.

const CALLBACK_PATH: &str = "/api/nex/login/callback";
const LOGIN_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// codeany.ai, or `CODEANY_SITE_URL` for a local site.
fn site_url() -> String {
    std::env::var("CODEANY_SITE_URL")
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| "https://codeany.ai".into())
        .trim_end_matches('/')
        .to_string()
}

/// Where a browser sign-in stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Login {
    Idle,
    /// Waiting for the browser to come back.
    Pending,
    Failed(String),
}

static LOGIN: Mutex<(Login, Option<tokio::task::JoinHandle<()>>)> = Mutex::new((Login::Idle, None));

pub fn login_status() -> Login {
    LOGIN.lock().unwrap().0.clone()
}

fn set_login(state: Login) {
    LOGIN.lock().unwrap().0 = state;
}

/// Give up on a browser sign-in: its link stops working.
pub fn cancel_login() {
    let mut login = LOGIN.lock().unwrap();
    if let Some(task) = login.1.take() {
        task.abort();
    }
    login.0 = Login::Idle;
}

/// Start "Sign in with codeany.ai": listen on a loopback port and return
/// the page to open in the browser. [`login_status`] follows it.
pub async fn start_login(host: bool) -> Result<String> {
    cancel_login();
    let state = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let name = device_name();
    let (url, listener) = agl_bridge::spawn({
        let (state, name) = (state.clone(), name.clone());
        async move {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
            let port = listener.local_addr()?.port();
            let mut url = url::Url::parse(&format!("{}/connect/codeany", site_url()))?;
            url.query_pairs_mut()
                .append_pair("callback", &format!("http://127.0.0.1:{port}{CALLBACK_PATH}"))
                .append_pair("state", &state)
                .append_pair("device", &name);
            anyhow::Ok((url.to_string(), listener))
        }
    })
    .await?;
    let task = agl_bridge::runtime().spawn(async move {
        let deadline = tokio::time::Instant::now() + LOGIN_TTL;
        loop {
            let accepted = tokio::time::timeout_at(deadline, listener.accept()).await;
            let Ok(Ok((socket, _))) = accepted else {
                set_login(Login::Failed(t("sign-in timed out; start again").into()));
                break;
            };
            if serve_callback(socket, &state, &name, host).await {
                break;
            }
        }
    });
    let mut login = LOGIN.lock().unwrap();
    login.0 = Login::Pending;
    login.1 = Some(task);
    Ok(url)
}

/// Answer one request to the loopback port; true once the sign-in settled.
async fn serve_callback(mut socket: tokio::net::TcpStream, expected: &str, name: &str, host: bool) -> bool {
    let Some(target) = read_request_target(&mut socket).await else {
        return false;
    };
    let Ok(url) = url::Url::parse(&format!("http://127.0.0.1{target}")) else {
        let _ = respond(&mut socket, 400, "Bad request").await;
        return false;
    };
    if url.path() != CALLBACK_PATH {
        let _ = respond(&mut socket, 404, "Not found").await;
        return false;
    }
    let params: std::collections::HashMap<String, String> = url.query_pairs().into_owned().collect();
    let state = params.get("state").map(String::as_str).unwrap_or("");
    if state != expected {
        // A sign-in this app never started, or someone else's: refuse it
        // and keep waiting for the real one.
        let _ = respond(&mut socket, 400, t("This sign-in link is unknown or expired.")).await;
        return false;
    }
    let code = params.get("code").map(String::as_str).unwrap_or("");
    let result = if code.is_empty() {
        Err(anyhow!(t("sign-in was not approved")))
    } else {
        exchange(code, state).await.and_then(|(server, credential, account)| {
            if STATE.lock().unwrap().account.is_some() {
                anyhow::bail!(t("already signed in; sign out first"));
            }
            link(server, credential, account, host)
        })
    };
    let page = match &result {
        Ok(()) => {
            set_login(Login::Idle);
            tf("Signed in as {name}. You can return to CodeAny.", &[("name", device_name_or(name))])
        }
        Err(err) => {
            set_login(Login::Failed(format!("{err:#}")));
            tf("Sign-in failed: {err}", &[("err", format!("{err:#}"))])
        }
    };
    let _ = respond(&mut socket, 200, &page).await;
    true
}

fn device_name_or(name: &str) -> String {
    if name.is_empty() { t("this device").into() } else { name.to_string() }
}

#[derive(Deserialize)]
struct ExchangeBody {
    code: Option<i64>,
    message: Option<String>,
    data: Option<ExchangeData>,
}

#[derive(Deserialize)]
struct ExchangeData {
    server: Option<String>,
    account: Option<String>,
    credential: Option<DeviceCredential>,
}

async fn exchange(code: &str, state: &str) -> Result<(String, DeviceCredential, Option<String>)> {
    let resp = reqwest::Client::new()
        .post(format!("{}/api/nex/exchange", site_url()))
        .json(&serde_json::json!({ "code": code, "state": state }))
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| anyhow!("cannot reach codeany.ai: {e}"))?;
    let status = resp.status();
    let body: Option<ExchangeBody> = resp.json().await.ok();
    let body = match body {
        Some(body) if status.is_success() && body.code == Some(0) => body,
        Some(ExchangeBody { message: Some(message), .. }) if !message.is_empty() => anyhow::bail!(message),
        _ => anyhow::bail!("codeany.ai answered HTTP {}", status.as_u16()),
    };
    let data = body.data.ok_or_else(|| anyhow!("codeany.ai returned no credential"))?;
    match (data.server, data.credential) {
        (Some(server), Some(credential))
            if !credential.device_id.is_empty() && !credential.device_token.is_empty() =>
        {
            Ok((server, credential, data.account.filter(|a| !a.is_empty())))
        }
        _ => anyhow::bail!("codeany.ai returned an incomplete credential"),
    }
}

/// The request head's target (`/path?query`), for a GET.
async fn read_request_target(socket: &mut tokio::net::TcpStream) -> Option<String> {
    use tokio::io::AsyncReadExt as _;
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    loop {
        let n = tokio::time::timeout(std::time::Duration::from_secs(10), socket.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16 * 1024 {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let mut parts = head.lines().next()?.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    (method == "GET").then(|| target.to_string())
}

async fn respond(socket: &mut tokio::net::TcpStream, status: u16, message: &str) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Not Found",
    };
    let escaped = message.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let body = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\">\
         <title>CodeAny</title><body style=\"font:16px -apple-system,system-ui,sans-serif;padding:48px 24px;text-align:center;color:#333\">\
         <p>{escaped}</p></body>"
    );
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await?;
    socket.write_all(body.as_bytes()).await?;
    socket.shutdown().await
}

/// Complete an OAuth codeany.ai login on this running core (used by `codeany login`).
pub async fn complete_login(code: &str, state: &str, host: bool, force: bool) -> Result<Status> {
    let (server, credential, account) = exchange(code, state).await?;
    if !force && STATE.lock().unwrap().account.is_some() {
        anyhow::bail!(t("already signed in; sign out first"));
    }
    if force && let Ok(old) = client() {
        let old_id = old.device_id().to_string();
        let _ = agl_bridge::spawn(async move { old.revoke(&old_id).await }).await;
    }
    link(server, credential, account, host)?;
    if host {
        peer::enable_sharing_if_unset()?;
    }
    status().ok_or_else(|| anyhow!("failed to save account"))
}

/// Extract an OAuth `code` from either a pasted callback URL, query string, or raw code.
pub fn parse_oauth_input(input: &str, expected_state: &str) -> Result<Option<String>> {
    let trimmed = input
        .trim()
        .trim_matches(|c| matches!(c, '\'' | '"' | '<' | '>'))
        .trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        url::Url::parse(trimmed).ok()
    } else if trimmed.starts_with('/') {
        url::Url::parse(&format!("http://127.0.0.1{trimmed}")).ok()
    } else if trimmed.contains("code=") {
        url::Url::parse(&format!("http://127.0.0.1/?{}", trimmed.trim_start_matches('?'))).ok()
    } else {
        None
    };
    if let Some(url) = parsed {
        let params: HashMap<String, String> = url.query_pairs().into_owned().collect();
        if let Some(state) = params.get("state").filter(|s| !s.is_empty())
            && state != expected_state
        {
            anyhow::bail!("The pasted URL belongs to a different sign-in session. Please paste the URL from this session.");
        }
        if let Some(code) = params.get("code").filter(|c| !c.is_empty()) {
            return Ok(Some(code.clone()));
        }
        anyhow::bail!("No authorization code found in the pasted URL.");
    }
    if trimmed.chars().any(char::is_whitespace) {
        anyhow::bail!("Please paste the redirected callback URL or authorization code.");
    }
    Ok(Some(trimmed.to_string()))
}

fn try_open_browser_cli(url: &str) {
    // Only auto-open on local desktop sessions, never over SSH or headless Linux.
    if std::env::var_os("SSH_CONNECTION").is_some()
        || std::env::var_os("SSH_CLIENT").is_some()
        || std::env::var_os("SSH_TTY").is_some()
    {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some() {
            let _ = std::process::Command::new("xdg-open")
                .arg(url)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    }
    #[cfg(windows)]
    {
        // Invoke rundll32 directly instead of `cmd /C start`: cmd.exe treats
        // unescaped `&` in OAuth query strings as a command separator, truncating
        // the URL before `&state=...` and printing shell errors to stderr.
        let _ = crate::command("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

fn spawn_terminal_line_reader() -> tokio::sync::mpsc::UnboundedReceiver<String> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        use std::io::BufRead as _;
        #[cfg(unix)]
        let tty = std::fs::File::open("/dev/tty").ok();
        #[cfg(not(unix))]
        let tty: Option<std::fs::File> = None;

        if let Some(file) = tty {
            let mut reader = std::io::BufReader::new(file);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        } else {
            let stdin = std::io::stdin();
            let mut reader = stdin.lock();
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
    rx
}

/// `codeany login [--force]`: sign this machine in with a codeany.ai account
/// through OAuth, supporting both local browser loopback and remote terminal paste.
pub fn login_cli(args: &[String]) -> i32 {
    let mut force = false;
    for arg in args.iter().skip(1) {
        match arg.as_str() {
            "--force" | "-f" => force = true,
            "-h" | "--help" => {
                println!("usage: codeany login [--force]\n\nSign in with your codeany.ai account to connect this machine.");
                return 0;
            }
            other => {
                eprintln!("codeany: unknown option '{other}'\nusage: codeany login [--force]");
                return 2;
            }
        }
    }
    match agl_bridge::runtime().block_on(run_login_cli(force)) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("codeany: {}", describe_error(&err));
            1
        }
    }
}

async fn finish_cli_login(code: &str, state: &str, force: bool, daemon_running: bool) -> Result<Option<String>> {
    if daemon_running {
        let value = crate::device_cli::desktop_call(
            "devices.complete_login",
            serde_json::json!({ "code": code, "state": state, "host": true, "force": force }),
        )?;
        let status: Status = serde_json::from_value(value)?;
        return Ok(status.account);
    }
    let (server, credential, account) = exchange(code, state).await?;
    let email = account.clone();
    save(&Account {
        server: server.trim().trim_end_matches('/').to_string(),
        credential,
        host: true,
        account,
    })?;
    peer::enable_sharing_if_unset()?;
    Ok(email)
}

async fn run_login_cli(force: bool) -> Result<()> {
    let lock = crate::serve::lock().ok();
    let daemon_running = lock.is_none();

    if !force {
        if daemon_running {
            if let Ok(state_val) = crate::device_cli::desktop_call("devices.state", serde_json::Value::Null)
                && let Ok(state) = serde_json::from_value::<crate::desktop_devices::State>(state_val)
                && let Some(status) = state.account
            {
                let who = status.account.as_deref().unwrap_or(&status.device_id);
                println!("Already signed in to codeany.ai ({who}). Use `codeany login --force` to sign in again.");
                return Ok(());
            }
        } else if let Ok(text) = std::fs::read_to_string(path())
            && let Ok(saved) = serde_json::from_str::<Account>(&text)
            && let Ok(client) = NexClient::new(&saved.server, saved.credential.clone())
            && client.whoami().await.is_ok()
        {
            let who = saved.account.as_deref().unwrap_or(&saved.credential.device_id);
            println!("Already signed in to codeany.ai ({who}). Use `codeany login --force` to sign in again.");
            return Ok(());
        }
    }

    let state = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let name = device_name();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let mut url = url::Url::parse(&format!("{}/connect/codeany", site_url()))?;
    url.query_pairs_mut()
        .append_pair("callback", &format!("http://127.0.0.1:{port}{CALLBACK_PATH}"))
        .append_pair("state", &state)
        .append_pair("device", &name);
    let auth_url = url.to_string();

    println!("\nOpen this URL in your browser to sign in with codeany.ai:\n\n  {auth_url}\n");
    println!("Sign in with the same codeany.ai account used on your desktop app.");
    println!("If this is a remote server without a local browser, approve access in your");
    println!("computer's browser, then paste the redirected URL (or code) here and press Enter:");
    use std::io::Write as _;
    print!("> ");
    let _ = std::io::stdout().flush();

    try_open_browser_cli(&auth_url);

    let mut lines = Some(spawn_terminal_line_reader());
    let deadline = tokio::time::Instant::now() + LOGIN_TTL;

    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                anyhow::bail!("Sign-in timed out. Run `codeany login` to try again.");
            }
            accepted = listener.accept() => {
                let Ok((mut socket, _)) = accepted else { continue };
                let Some(target) = read_request_target(&mut socket).await else { continue };
                let Ok(cb_url) = url::Url::parse(&format!("http://127.0.0.1{target}")) else {
                    let _ = respond(&mut socket, 400, "Bad request").await;
                    continue;
                };
                if cb_url.path() != CALLBACK_PATH {
                    let _ = respond(&mut socket, 404, "Not found").await;
                    continue;
                }
                let params: HashMap<String, String> = cb_url.query_pairs().into_owned().collect();
                if params.get("state").map(String::as_str).unwrap_or("") != state {
                    let _ = respond(&mut socket, 400, "This sign-in link is unknown or expired.").await;
                    continue;
                }
                let code = params.get("code").map(String::as_str).unwrap_or("");
                if code.is_empty() {
                    let _ = respond(&mut socket, 400, "Sign-in was not approved.").await;
                    anyhow::bail!("sign-in was not approved");
                }
                match finish_cli_login(code, &state, force, daemon_running).await {
                    Ok(email) => {
                        let page = format!("Signed in as {}. You can return to CodeAny.", device_name_or(&name));
                        let _ = respond(&mut socket, 200, &page).await;
                        let who = email.map(|e| format!(" ({e})")).unwrap_or_default();
                        println!("\nSigned in to codeany.ai{who} as {name}.");
                        println!("This machine will appear in Settings → Devices in CodeAny.");
                        return Ok(());
                    }
                    Err(err) => {
                        let _ = respond(&mut socket, 500, &format!("Sign-in failed: {err:#}")).await;
                        return Err(err);
                    }
                }
            }
            line = async { lines.as_mut().unwrap().recv().await }, if lines.is_some() => {
                let Some(line) = line else {
                    // No interactive terminal available; keep waiting for loopback callback.
                    lines = None;
                    continue;
                };
                match parse_oauth_input(&line, &state) {
                    Ok(None) => {
                        print!("> ");
                        let _ = std::io::stdout().flush();
                    }
                    Ok(Some(code)) => {
                        let email = finish_cli_login(&code, &state, force, daemon_running).await?;
                        let who = email.map(|e| format!(" ({e})")).unwrap_or_default();
                        println!("Signed in to codeany.ai{who} as {name}.");
                        println!("This machine will appear in Settings → Devices in CodeAny.");
                        return Ok(());
                    }
                    Err(err) => {
                        eprintln!("codeany: {err:#}");
                        print!("> ");
                        let _ = std::io::stdout().flush();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod login_tests {
    use super::parse_oauth_input;

    #[test]
    fn parses_callback_url_query_and_raw_code() {
        let state = "abc123";
        assert_eq!(
            parse_oauth_input(
                "http://127.0.0.1:41234/api/nex/login/callback?code=CODE_1&state=abc123",
                state,
            )
            .unwrap()
            .as_deref(),
            Some("CODE_1")
        );
        assert_eq!(
            parse_oauth_input("?code=CODE_2&state=abc123", state).unwrap().as_deref(),
            Some("CODE_2")
        );
        assert_eq!(
            parse_oauth_input("  CODE_3  ", state).unwrap().as_deref(),
            Some("CODE_3")
        );
        assert_eq!(parse_oauth_input("   ", state).unwrap(), None);
        assert!(parse_oauth_input(
            "http://127.0.0.1:41234/api/nex/login/callback?code=CODE_1&state=wrong",
            state,
        )
        .is_err());
    }

    #[test]
    fn fallback_peer_id_preserves_route_id_across_transient_relay_errors() {
        use super::{Device, fallback_peer_id};
        use crate::peer::Peer;

        let make_peer = |pk: &str, nex_id: Option<&str>| Peer {
            public_key: pk.into(),
            name: "mini".into(),
            endpoints: Vec::new(),
            nex_device_id: nex_id.map(str::to_string),
            added_at: 0,
            pending: false,
            alias: None,
        };
        let make_device = |id: &str, peer: Option<Peer>| Device {
            id: id.into(),
            name: "mini".into(),
            app: None,
            is_self: false,
            via_account: true,
            account_online: true,
            shares: true,
            peer,
            requires_pairing: false,
            direct: None,
            relay_rtt: None,
            last_seen_at: None,
            ssh: false,
            version: None,
            self_update: false,
            server: false,
        };

        let mini = make_peer("nexpk1.mini", Some("dev_mini"));
        let paired_only = make_peer("nexpk1.other", Some("dev_other_account"));

        // Warm cache: transient relay error keeps each peer's previously used route id.
        let previous = vec![
            make_device("dev_mini", Some(mini.clone())),
            make_device(&paired_only.id(), Some(paired_only.clone())),
        ];
        assert_eq!(fallback_peer_id(&mini, true, &previous, &[]), "dev_mini");
        assert_eq!(fallback_peer_id(&paired_only, true, &previous, &[]), paired_only.id());

        // Cold start with transient relay error: reuse linked nex_device_id.
        assert_eq!(fallback_peer_id(&mini, true, &[], &[]), "dev_mini");

        // When relay succeeded (or signed out), unmatched peers stay on their peer: id.
        assert_eq!(fallback_peer_id(&mini, false, &previous, &[]), mini.id());
        assert_eq!(fallback_peer_id(&paired_only, false, &previous, &[]), paired_only.id());
    }
}
