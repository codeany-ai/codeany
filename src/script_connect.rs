//! Commands copied from Settings to a server terminal. Only the short-lived
//! invitation travels to the server. The installer's URL carries no credential.
use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use crate::remote::EnrollmentInvite;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Unix,
    Windows,
}

#[derive(Serialize, Deserialize)]
pub struct ScriptCommand {
    pub command: String,
    pub expires_at: i64,
}

pub fn command(platform: Platform, invite: &EnrollmentInvite) -> Result<ScriptCommand> {
    let file = match platform {
        Platform::Unix => "install.sh",
        Platform::Windows => "install.ps1",
    };
    let cdn = url::Url::parse(&crate::paths::server_cdn())?;
    ensure!(
        matches!(cdn.scheme(), "https" | "http") && cdn.host().is_some()
            && cdn.username().is_empty() && cdn.password().is_none()
            && cdn.query().is_none() && cdn.fragment().is_none(),
        "invalid installer CDN base URL"
    );
    let cdn = cdn.as_str().trim_end_matches('/');
    let url = format!("{cdn}/releases/{}/{file}", env!("CARGO_PKG_VERSION"));
    let custom = cdn != crate::paths::DEFAULT_SERVER_CDN;
    let json = serde_json::to_string(invite)?;
    let command = match platform {
        Platform::Unix => {
            let quote = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
            let source = if custom { format!("CODEANY_CDN={} ", quote(cdn)) } else { String::new() };
            // stdin stays available to the installer. A failed or partial
            // download exits before executing any part of the script.
            format!(
                r#"printf '%s\n' {} | (f=$(mktemp) && trap 'rm -f "$f"' EXIT && curl -fsSL {} -o "$f" && {source}sh "$f" --connect)"#,
                quote(&json), quote(&url),
            )
        }
        Platform::Windows => {
            // Keep arbitrary UTF-8 and PowerShell metacharacters literal,
            // including the typographic quotes that PowerShell parses as syntax.
            let data = STANDARD.encode(json);
            let url = url.replace('\'', "''");
            let source = if custom { format!(" -PackageCdn '{}'", cdn.replace('\'', "''")) } else { String::new() };
            format!(
                "& ([scriptblock]::Create((Invoke-RestMethod -ErrorAction Stop -Uri '{url}'))){source} -Enrollment ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{data}')))"
            )
        }
    };
    Ok(ScriptCommand { command, expires_at: invite.expires_at })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn copied_command_delivers_invitation_as_data() {
        let invite = EnrollmentInvite {
            server: "https://relay.example/".into(),
            account_id: "account ' “测试” & $(echo unexpected)".into(),
            code: "one-time-test".into(),
            expires_at: 1_800_000_000,
        };
        let expected = serde_json::to_string(&invite).unwrap();

        #[cfg(unix)]
        {
            let cmd = command(Platform::Unix, &invite).unwrap();
            assert_eq!(cmd.expires_at, invite.expires_at);
            let run = |mock: &str| {
                Command::new("sh").arg("-c").arg(format!("{mock}\n{}", cmd.command)).output().unwrap()
            };
            let download = r#"curl() { printf '%s\n' 'test "$1" = --connect && cat' > "$4"; }"#;
            let output = run(download);
            assert!(output.status.success());
            assert_eq!(String::from_utf8(output.stdout).unwrap().trim_end(), expected);

            let partial = run(r#"curl() { echo 'echo partial' > "$4"; return 1; }"#);
            assert!(!partial.status.success());
            assert!(partial.stdout.is_empty());
        }
        #[cfg(windows)]
        {
            let cmd = command(Platform::Windows, &invite).unwrap();
            let mock = r#"function Invoke-RestMethod { 'param($Enrollment, $PackageCdn) [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($Enrollment))' }"#;
            let output = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &format!("{mock}\n{}", cmd.command)])
                .output().unwrap();
            assert!(output.status.success());
            assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), STANDARD.encode(expected));
        }
    }
}
