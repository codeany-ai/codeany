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
    Agent,
}

#[derive(Serialize, Deserialize)]
pub struct ScriptCommand {
    pub command: String,
}

pub fn command(platform: Platform) -> Result<ScriptCommand> {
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
    let custom = cdn != crate::paths::DEFAULT_SERVER_CDN;
    let command = match platform {
        Platform::Unix => {
            let url = format!("{cdn}/scripts/headless-codeany/install.sh");
            let quote = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
            let source = if custom { format!("CODEANY_CDN={} ", quote(cdn)) } else { String::new() };
            format!("curl -fsSL {} | {source}sh -s -- --login", quote(&url))
        }
        Platform::Windows => {
            let url = format!("{cdn}/scripts/headless-codeany/install.ps1").replace('\'', "''");
            let source = if custom { format!(" -PackageCdn '{}'", cdn.replace('\'', "''")) } else { String::new() };
            format!(
                "& ([scriptblock]::Create((Invoke-RestMethod -ErrorAction Stop -Uri '{url}'))){source} -Login"
            )
        }
        Platform::Agent => crate::i18n::tf(
            "Read and follow {url} to install and set up the CodeAny server on this machine, start the background service, and guide me through signing in with my codeany.ai account.",
            &[("url", format!("{cdn}/skills/headless-codeany/SKILL.md"))],
        ),
    };
    Ok(ScriptCommand { command })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_commands_use_oauth_login_without_relay_details() {
        let unix = command(Platform::Unix).unwrap();
        assert!(unix.command.contains("/scripts/headless-codeany/install.sh"));
        assert!(unix.command.contains("--login"));
        assert!(!unix.command.contains("nex"));
        assert!(!unix.command.contains("account_id"));

        let win = command(Platform::Windows).unwrap();
        assert!(win.command.contains("/scripts/headless-codeany/install.ps1"));
        assert!(win.command.contains("-Login"));
        assert!(!win.command.contains("nex"));
        assert!(!win.command.contains("Enrollment"));

        let agent = command(Platform::Agent).unwrap();
        assert!(agent.command.contains("/skills/headless-codeany/SKILL.md"));
        assert!(!agent.command.contains("nex"));
        assert!(!agent.command.contains("account_id"));
    }
}
