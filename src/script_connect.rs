//! Commands copied from Settings to a server terminal. They carry no relay
//! URL or secret: the installer sets up CodeAny on the server, then guides the
//! user through signing in with their codeany.ai account via OAuth.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Unix,
    Windows,
}

#[derive(Serialize, Deserialize)]
pub struct ScriptCommand {
    pub command: String,
}

pub fn command(platform: Platform) -> Result<ScriptCommand> {
    let file = match platform {
        Platform::Unix => "install.sh",
        Platform::Windows => "install.ps1",
    };
    let cdn = url::Url::parse(&crate::paths::server_cdn())?;
    ensure!(
        matches!(cdn.scheme(), "https" | "http")
            && cdn.host().is_some()
            && cdn.username().is_empty()
            && cdn.password().is_none()
            && cdn.query().is_none()
            && cdn.fragment().is_none(),
        "invalid installer CDN base URL"
    );
    let cdn = cdn.as_str().trim_end_matches('/');
    let url = format!("{cdn}/{file}");
    let custom = cdn != crate::paths::DEFAULT_SERVER_CDN;
    let command = match platform {
        Platform::Unix => {
            let quote = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
            let source = if custom { format!("CODEANY_CDN={} ", quote(cdn)) } else { String::new() };
            format!("curl -fsSL {} | {source}sh -s -- --login", quote(&url))
        }
        Platform::Windows => {
            let url = url.replace('\'', "''");
            let source = if custom { format!(" -PackageCdn '{}'", cdn.replace('\'', "''")) } else { String::new() };
            format!(
                "& ([scriptblock]::Create((Invoke-RestMethod -ErrorAction Stop -Uri '{url}'))){source} -Login"
            )
        }
    };
    Ok(ScriptCommand { command })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_commands_use_oauth_login_without_relay_details() {
        let unix = command(Platform::Unix).unwrap();
        assert!(unix.command.contains("/install.sh"));
        assert!(unix.command.contains("--login"));
        assert!(!unix.command.contains("nex"));
        assert!(!unix.command.contains("account_id"));

        let win = command(Platform::Windows).unwrap();
        assert!(win.command.contains("/install.ps1"));
        assert!(win.command.contains("-Login"));
        assert!(!win.command.contains("nex"));
        assert!(!win.command.contains("Enrollment"));
    }
}
