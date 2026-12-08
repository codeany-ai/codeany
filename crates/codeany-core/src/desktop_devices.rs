//! Device administration for the desktop window. These methods are carried by
//! the authenticated local desktop socket. Paired devices use the separate
//! thread and agent services and cannot call these methods.
use std::{num::NonZeroU16, time::Duration};

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{peer, remote, ssh};

#[derive(Clone, Serialize, Deserialize)]
pub struct PairRequest {
    pub name: String,
    pub public_key: String,
    pub code: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct State {
    pub account: Option<remote::Status>,
    pub login: remote::Login,
    pub requests: Vec<PairRequest>,
    pub invite_left: Option<Duration>,
    pub verified: usize,
    pub hosting: bool,
    pub strict: bool,
    pub ssh_connections: std::collections::HashMap<String, crate::agl_bridge::ConnState>,
    pub default_port: u16,
    pub configured_port: Option<NonZeroU16>,
    pub port_override: Option<u16>,
    pub port: Option<u16>,
    pub listen_error: Option<String>,
}

impl State {
    fn read() -> Self {
        Self {
            account: remote::status(),
            login: remote::login_status(),
            requests: peer::requests()
                .into_iter()
                .map(|r| PairRequest {
                    code: r.code(),
                    name: r.name,
                    public_key: r.public_key,
                })
                .collect(),
            invite_left: peer::invite_expires_in(),
            verified: peer::peers().iter().filter(|p| !p.pending).count(),
            hosting: remote::hosting(),
            strict: peer::strict(),
            ssh_connections: ssh::servers()
                .into_iter()
                .filter_map(|s| {
                    crate::agl_bridge::state_of(&s.machine()).map(|state| (s.id, state))
                })
                .collect(),
            default_port: peer::default_port(),
            configured_port: peer::configured_port(),
            port_override: peer::port_override(),
            port: peer::port(),
            listen_error: peer::listen_error(),
        }
    }
}

pub async fn serve(method: &str, params: Value) -> Result<Value> {
    // Preserve relay error types long enough to translate account and
    // connection errors. The local RPC transports only their text.
    handle(method, params)
        .await
        .map_err(|err| anyhow!(remote::describe_error(&err)))
}

async fn handle(method: &str, params: Value) -> Result<Value> {
    let arg = |key: &str| {
        params[key]
            .as_str()
            .ok_or_else(|| anyhow!("{key} is required"))
    };
    let on = || {
        params["enabled"]
            .as_bool()
            .ok_or_else(|| anyhow!("enabled is required"))
    };
    match method {
        "devices.state" => return Ok(serde_json::to_value(State::read())?),
        "devices.list" => {
            return Ok(serde_json::to_value(remote::devices().await?)?);
        }
        "devices.rename" => remote::rename(arg("id")?.into(), arg("name")?.into()).await?,
        "devices.measure" => remote::remeasure().await?,
        "devices.join" => {
            return Ok(json!(
                remote::join(arg("server")?, arg("code")?, true).await?
            ));
        }
        "devices.login" => return Ok(json!(remote::start_login(true).await?)),
        "devices.complete_login" => {
            let code = arg("code")?;
            let state = arg("state")?;
            let host = params["host"].as_bool().unwrap_or(true);
            let force = params["force"].as_bool().unwrap_or(false);
            return Ok(serde_json::to_value(
                remote::complete_login(code, state, host, force).await?,
            )?);
        }
        "devices.cancel_login" => remote::cancel_login(),
        "devices.sign_out" => remote::sign_out().await?,
        "devices.revoke" => remote::revoke(arg("id")?.into()).await?,
        "devices.invite" => return Ok(json!(peer::new_invite())),
        "devices.script_command" => {
            let platform = serde_json::from_value(params["platform"].clone())?;
            return Ok(serde_json::to_value(crate::script_connect::command(platform)?)?);
        }
        "devices.latest_server_version" => {
            return Ok(json!(crate::server_updater::cached_latest_version().await));
        }
        "devices.update_self" => {
            return Ok(serde_json::to_value(crate::server_updater::trigger_update().await?)?);
        }
        "devices.update_remote" => {
            let id = arg("id")?;
            let reply = crate::agl_bridge::backend_for(Some(id), crate::sync::SERVICE)
                .call("core.update", json!({}))
                .await?;
            return Ok(reply);
        }
        "devices.accept" => {
            if peer::accept(arg("key")?).is_none() {
                bail!("this pairing request is no longer pending");
            }
            let _ = remote::set_hosting(true);
        }
        "devices.decline" => peer::decline(arg("key")?),
        "devices.unpair" => peer::remove(arg("key")?),
        "devices.pair" => {
            return Ok(serde_json::to_value(
                peer::pair_with_code(arg("code")?.into()).await?,
            )?);
        }
        "devices.pair_account" => {
            return Ok(serde_json::to_value(
                peer::pair_with_device(arg("id")?.into()).await?,
            )?);
        }
        "devices.check" => return Ok(json!(peer::check(arg("key")?).await?)),
        "devices.set_hosting" => remote::set_hosting(on()?)?,
        "devices.set_strict" => peer::set_strict(on()?),
        "devices.save_port" => peer::save_port(serde_json::from_value(params)?)?,
        "devices.ssh_save" => {
            let server = ssh::save(serde_json::from_value(params)?)?;
            let _ = crate::agl_bridge::backend(Some(&server.machine()));
        }
        "devices.ssh_share" => return Ok(json!(ssh::share_with_account(arg("id")?).await?)),
        "devices.enroll_ssh" => {
            return Ok(json!(remote::enroll(arg("server")?, arg("account_id")?, arg("code")?).await?));
        }
        "devices.ssh_remove" => ssh::remove(arg("id")?)?,
        "devices.ssh_test" => return Ok(json!(ssh::test(serde_json::from_value(params)?).await?)),
        _ => bail!("unknown device administration method '{method}'"),
    }
    Ok(Value::Null)
}

pub async fn call<T: serde::de::DeserializeOwned + Send + 'static>(
    method: &'static str,
    params: Value,
) -> Result<T> {
    crate::rt::blocking(move || {
        Ok(serde_json::from_value(crate::device_cli::desktop_call(
            method, params,
        )?)?)
    })
    .await
}
