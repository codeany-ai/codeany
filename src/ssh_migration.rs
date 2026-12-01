//! Move a legacy SSH record to its owner. A retry with the same source
//! record is acknowledged even if the user has since edited it on the
//! server. Independently changed records are retained on both sides.
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::threads::{Store, Thread, Workspace};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Record {
    Workspace(Workspace),
    Thread(Thread),
}

impl Record {
    pub fn key(&self) -> String {
        match self {
            Self::Workspace(w) => format!("workspace/{}", w.id),
            Self::Thread(t) => format!("thread/{}", t.id),
        }
    }

    /// CodeAny stores pasted attachments and tool screenshots in its own
    /// profile on the former owner. User-picked paths outside the profile
    /// are references, never files to read on behalf of a remote device.
    pub async fn transfer_assets(&mut self, machine: &str) -> Result<()> {
        use crate::threads::ChatItem;
        use base64::Engine as _;
        let Self::Thread(thread) = self else {
            return Ok(());
        };
        let root = crate::paths::images();
        let service = crate::agl_bridge::backend_for(Some(machine), crate::sync::SERVICE);
        for item in &mut thread.items {
            let paths = match item {
                ChatItem::User(message) => &mut message.images,
                ChatItem::Tool { images, .. } => images,
                _ => continue,
            };
            for path in paths.iter_mut().filter(|p| p.starts_with(&root)) {
                let source = match path.canonicalize() {
                    Ok(p) => p,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err.into()),
                };
                if !source.starts_with(root.canonicalize()?) {
                    bail!("attachment outside the CodeAny profile: {}", path.display());
                }
                let name = source
                    .file_name()
                    .ok_or_else(|| anyhow!("invalid attachment name"))?
                    .to_string_lossy();
                let data =
                    base64::engine::general_purpose::STANDARD.encode(std::fs::read(&source)?);
                let reply = service
                    .call(
                        "ssh.asset",
                        serde_json::json!({ "name": name, "data": data }),
                    )
                    .await?;
                *path = reply["path"]
                    .as_str()
                    .ok_or_else(|| anyhow!("server did not return the attachment path"))?
                    .into();
            }
        }
        Ok(())
    }

    fn digest(&self) -> Result<String> {
        // Serialize through Value so HashMaps have deterministic key order.
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&serde_json::to_value(self)?)?)
        ))
    }

    pub(crate) fn apply(self, source: &str, store: &mut Store) -> Result<()> {
        if let Self::Thread(thread) = &self {
            anyhow::ensure!(
                !thread.is_bot_space() && !store.threads.iter().any(|t| t.id == thread.id && t.is_bot_space()),
                "bot chats stay on their owning device"
            );
        }
        let db = store
            .db
            .as_ref()
            .ok_or_else(|| anyhow!("CodeAny could not open its database"))?;
        let key = format!("ssh_import/{source}/{}", self.key());
        let want = self.digest()?;
        let previous: Option<String> = db.setting(&key);
        if previous.as_ref() == Some(&want) {
            return Ok(());
        }
        let existing = match &self {
            Self::Thread(t) if t.machine.is_none() => store
                .threads
                .iter()
                .find(|e| e.id == t.id)
                .cloned()
                .map(Self::Thread),
            Self::Workspace(w) if w.device.is_none() => store
                .workspaces
                .iter()
                .find(|e| e.id == w.id)
                .cloned()
                .map(Self::Workspace),
            _ => bail!("only local records can be imported"),
        };
        if let Some(existing) = &existing {
            let current = existing.digest()?;
            if current != want && previous.as_ref() != Some(&current) {
                bail!(
                    "{} already exists on this server with different contents",
                    self.key()
                );
            }
        } else if previous.is_some() {
            bail!("{} was removed on this server after import", self.key());
        }
        crate::db::flush();
        match &self {
            Self::Thread(t) => {
                if t.project.is_none() {
                    link_workdir(t.id)?;
                }
                db.save_ssh_import(&key, &want, Some(t), None)?;
            }
            Self::Workspace(w) => {
                let mut workspaces: Vec<_> = store
                    .workspaces
                    .iter()
                    .filter(|ws| crate::threads::kept_here(ws.device.as_deref()))
                    .cloned()
                    .collect();
                if let Some(existing) = workspaces.iter_mut().find(|v| v.id == w.id) {
                    *existing = w.clone();
                } else {
                    workspaces.push(w.clone());
                }
                db.save_ssh_import(&key, &want, None, Some(&workspaces))?;
            }
        }
        match self {
            Self::Thread(t) => {
                store.threads.retain(|other| other.id != t.id);
                store.threads.push(t);
            }
            Self::Workspace(w) => {
                if let Some(existing) = store.workspaces.iter_mut().find(|v| v.id == w.id) {
                    *existing = w;
                } else {
                    store.workspaces.push(w);
                }
            }
        }
        store.save();
        Ok(())
    }
}

pub(crate) fn records(store: &Store, machine: &str) -> Vec<Record> {
    let workspaces = store
        .workspaces
        .iter()
        .filter(|w| w.device.as_deref() == Some(machine))
        .cloned()
        .map(|mut w| {
            w.device = None;
            w.device_name = None;
            Record::Workspace(w)
        });
    let threads = store
        .threads
        .iter()
        .filter(|t| t.machine.as_deref() == Some(machine) && !t.is_bot_space())
        .cloned()
        .map(|mut t| {
            t.machine = None;
            t.machine_name = None;
            Record::Thread(t)
        });
    workspaces.chain(threads).collect()
}

/// Keep the working directory that project-less SSH conversations already
/// used. A conflicting new directory is left alone and blocks the migration.
fn link_workdir(id: u64) -> Result<()> {
    #[cfg(unix)]
    {
        let old = crate::paths::home()
            .join("remote/threads")
            .join(id.to_string());
        if old.try_exists()? {
            let target = crate::paths::thread_dir(id);
            if target.try_exists()? {
                if old.canonicalize()? != target.canonicalize()? {
                    bail!("two working directories exist for thread {id}");
                }
            } else {
                std::fs::create_dir_all(target.parent().expect("thread directory"))?;
                std::os::unix::fs::symlink(old, target)?;
            }
        }
    }
    let _ = id;
    Ok(())
}

/// SSH releases before the remote core kept their agent settings and a
/// standalone helper in this private subtree. The providers themselves use
/// this Unix account's usual login homes. Native session IDs are in Thread.
pub(crate) fn prepare_agent_home() -> Result<()> {
    let root = crate::paths::home().join("remote");
    if !root.join("agl").is_file() {
        return Ok(());
    }
    let old = root.join("home");
    let config = old.join("config.json");
    if config.try_exists()? && !agl::config::config_path().try_exists()? {
        let mut cfg: agl::config::Config = serde_json::from_slice(&std::fs::read(config)?)?;
        // Device credentials and sharing belong to the new core. Preserve
        // local custom agents, paths, access controls and session limits.
        cfg.machine_id.clear();
        cfg.hubs.clear();
        cfg.hub_url = None;
        cfg.hub_token = None;
        cfg.hub_pair_code = None;
        cfg.save()?;
    }
    crate::agl_bridge::runtime().spawn(async move {
        // Defer while an old client has work in flight. Closing a dead
        // process or touching an independently installed helper is unnecessary.
        while let Ok(Ok(true)) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            retire_legacy_if_idle(&old),
        )
        .await
        {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    });
    Ok(())
}

async fn retire_legacy_if_idle(home: &std::path::Path) -> Result<bool> {
    let info: serde_json::Value =
        serde_json::from_slice(&std::fs::read(home.join("daemon.json"))?)?;
    let port = info["port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .ok_or_else(|| anyhow!("missing port"))?;
    let token = info["token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("missing token"))?;
    let client = agl::client::Client::connect(port, token).await?;
    let status = client.call("daemon.status", serde_json::json!({})).await?;
    if status["pid"].as_u64().is_none()
        || status["pid"] != info["pid"]
        || status["managed"] != false
        || status["home"].as_str().map(std::path::Path::new) != Some(home)
    {
        return Ok(false);
    }
    if status["busy"].as_u64() != Some(0) {
        return Ok(true);
    }
    client
        .call("daemon.shutdown", serde_json::json!({}))
        .await?;
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db::Db, threads::ChatItem};

    #[test]
    fn import_commits_content_and_replays_without_overwriting_server_edits() {
        let _turn = crate::live::lock_test_feed();
        let temp = std::env::temp_dir().join(format!("codeany-import-{}", uuid::Uuid::new_v4()));
        let mut store = Store::default();
        store.db = Some(Db::open(&temp).unwrap());
        let mut thread = Thread::new(Some("/project".into()), "codex".into(), "full".into());
        thread.items.push(ChatItem::User("before migration".into()));
        let original = Record::Thread(thread.clone());
        original.clone().apply("source", &mut store).unwrap();
        let read = Db::open(&temp).unwrap().load_threads();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].items.len(), 1);

        store.threads[0].title = "edited on the server".into();
        original.apply("source", &mut store).unwrap();
        assert_eq!(store.threads[0].title, "edited on the server");
        thread.title = "conflicting edit on the client".into();
        assert!(Record::Thread(thread).apply("source", &mut store).is_err());
        assert_eq!(store.threads[0].title, "edited on the server");
        drop(store);
        let _ = std::fs::remove_file(temp);
    }
}
