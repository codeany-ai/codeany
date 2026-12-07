//! Runtime bridge between the local `imc` sidecar (WeChat iLink + Telegram)
//! and CodeAny's `hub::Engine`:
//! - Consumes `GET /v1/events/stream` SSE events from `imc`.
//! - Routes inbound IM messages (with media attachments) into the bound
//!   CodeAny Bot or Group chat thread so IM and desktop stay in sync.
//! - Maintains a `POST /v1/typing` heartbeat while the bot is working.
//! - Forwards bot replies (splitting `<bubble/>` into `<|split|>` and attaching
//!   generated images/files) back to the active IM chat.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{LazyLock, Mutex, OnceLock},
    time::Duration,
};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    bots::{self, GroupMessage},
    hub::Engine,
    imc::{self, Client, EventMediaRef, ImcEvent, SendMessageReq},
    rt,
    threads::{ImSource, UserMessage},
};

const TYPING_INTERVAL: Duration = Duration::from_millis(4500);
const TYPING_MAX_DURATION: Duration = Duration::from_secs(180);

/// Notification emitted by `hub::Engine::post_to_group` whenever a bot posts a
/// reply in a bot private chat or group chat.
#[derive(Clone, Debug)]
pub struct OutboundReply {
    pub thread_id: u64,
    pub target_kind: String, // "bot" | "group"
    pub target_id: String,
    pub bot_name: String,
    pub is_group: bool,
    pub text: String,
    pub images: Vec<PathBuf>,
    pub error: bool,
}

static OUTBOUND_TX: OnceLock<mpsc::UnboundedSender<OutboundReply>> = OnceLock::new();

/// Tracks the most recent inbound IM `(account_id, chat_id)` for a given
/// CodeAny chat thread so replies go straight back to the originating chat.
static ACTIVE_ROUTES: LazyLock<Mutex<HashMap<u64, (String, String)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Active typing heartbeat cancellation tokens keyed by `(account_id, chat_id)`.
static TYPING_TOKENS: LazyLock<Mutex<HashMap<(String, String), CancellationToken>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Record which IM channel (if any) originated the latest user turn on
/// `thread_id`. A non-IM message clears the active route so desktop-initiated
/// turns stay in CodeAny instead of broadcasting to external IMs.
pub fn note_user_message(thread_id: u64, im_source: Option<&ImSource>) {
    let mut routes = ACTIVE_ROUTES.lock().unwrap();
    match im_source {
        Some(src) if !src.account_id.is_empty() && !src.chat_id.is_empty() => {
            routes.insert(thread_id, (src.account_id.clone(), src.chat_id.clone()));
        }
        _ => {
            routes.remove(&thread_id);
        }
    }
}

/// Called synchronously from `hub::Engine::post_to_group` whenever a bot posts
/// a message into a private bot chat or group chat.
pub fn notify_group_reply(
    thread_id: u64,
    target_kind: &str,
    target_id: &str,
    bot_name: &str,
    is_group: bool,
    message: &GroupMessage,
) {
    if message.work_only() {
        return;
    }
    if message.text.trim().is_empty() && message.images.is_empty() {
        return;
    }
    let Some(tx) = OUTBOUND_TX.get() else { return };
    let _ = tx.send(OutboundReply {
        thread_id,
        target_kind: target_kind.to_string(),
        target_id: target_id.to_string(),
        bot_name: bot_name.to_string(),
        is_group,
        text: message.text.clone(),
        images: message.images.clone(),
        error: message.error,
    });
}

/// Start the IM bridge supervisor and outbound relay tasks on `serve`'s
/// local runtime. Safe to call once at engine startup; sleeps with zero
/// sidecar overhead until at least one IM binding is enabled.
pub fn start(engine: rt::Model<Engine>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<OutboundReply>();
    let _ = OUTBOUND_TX.set(tx);

    // Outbound relay task: forwards bot replies back to IM.
    tokio::task::spawn_local(async move {
        while let Some(reply) = rx.recv().await {
            handle_outbound_reply(reply).await;
        }
    });

    // Inbound SSE supervisor task.
    tokio::task::spawn_local(async move {
        let mut backoff_secs = 2u64;
        loop {
            let cfg = imc::load_config();
            if !cfg.has_active_bindings() {
                if !cfg.enabled {
                    imc::stop_sidecar().await;
                }
                imc::wait_bridge_wake().await;
                backoff_secs = 2;
                continue;
            }

            let client = match imc::ensure_running().await {
                Ok(c) => {
                    imc::set_bridge_error(None);
                    backoff_secs = 2;
                    c
                }
                Err(err) => {
                    eprintln!("codeany[im_bridge]: sidecar unavailable: {err:#}");
                    imc::set_bridge_error(Some(format!("{err:#}")));
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                        _ = imc::wait_bridge_wake() => {}
                    }
                    backoff_secs = (backoff_secs * 2).min(30);
                    continue;
                }
            };

            let cancel = CancellationToken::new();
            let cancel_on_wake = cancel.clone();
            let wake_watcher = tokio::task::spawn_local(async move {
                loop {
                    imc::wait_bridge_wake().await;
                    let latest = imc::load_config();
                    if !latest.has_active_bindings() {
                        cancel_on_wake.cancel();
                        break;
                    }
                }
            });

            let stream_engine = engine.clone();
            let stream_client = client.clone();
            let res = client
                .stream_events(cancel.clone(), move |ev| {
                    let eng = stream_engine.clone();
                    let cl = stream_client.clone();
                    async move {
                        handle_inbound_event(&eng, &cl, ev).await;
                    }
                })
                .await;

            wake_watcher.abort();
            if let Err(err) = res {
                if !cancel.is_cancelled() {
                    eprintln!("codeany[im_bridge]: event stream disconnected: {err:#}");
                    imc::set_bridge_error(Some(format!("{err:#}")));
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                        _ = imc::wait_bridge_wake() => {}
                    }
                    backoff_secs = (backoff_secs * 2).min(30);
                }
            }
        }
    });
}

async fn handle_inbound_event(engine: &rt::Model<Engine>, client: &Client, ev: ImcEvent) {
    match ev.kind.as_str() {
        "account.connected" => {
            eprintln!(
                "codeany[im_bridge]: account connected {} ({})",
                ev.account.id, ev.account.channel
            );
            let _ = client.ack_event(&ev.id).await;
        }
        "account.disconnected" => {
            eprintln!(
                "codeany[im_bridge]: account disconnected {} ({}): {}",
                ev.account.id, ev.account.channel, ev.reason
            );
            let _ = client.ack_event(&ev.id).await;
        }
        "message.received" => {
            let Some(msg) = ev.message else {
                let _ = client.ack_event(&ev.id).await;
                return;
            };
            let cfg = imc::load_config();
            let Some(binding) = cfg.binding_for_account(&ev.account.id).cloned() else {
                if msg.chat_type == "dm" {
                    let _ = send_notice(
                        client,
                        &ev.account.id,
                        &msg.chat_id,
                        "This IM bot is not linked to a CodeAny Bot yet. Bind it in CodeAny Settings → Integrations → IM Channels.",
                    )
                    .await;
                }
                let _ = client.ack_event(&ev.id).await;
                return;
            };
            if !cfg.enabled || !binding.enabled || binding.target_id.trim().is_empty() {
                if msg.chat_type == "dm" && cfg.enabled {
                    let _ = send_notice(
                        client,
                        &ev.account.id,
                        &msg.chat_id,
                        "No target CodeAny Bot is selected for this IM channel yet. Pick a Bot in CodeAny Settings → Integrations → IM Channels.",
                    )
                    .await;
                }
                let _ = client.ack_event(&ev.id).await;
                return;
            }

            // Handle Telegram Start Link pairing (`/start lnk_…`).
            if let Some(ref link) = msg.link {
                if link.valid {
                    let _ = imc::add_allowed_sender(&ev.account.id, &msg.sender.id);
                    imc::record_last_chat(&ev.account.id, &msg.chat_id);
                    let target_name = resolve_target_name(engine, &binding.target_kind, &binding.target_id);
                    let reply = format!(
                        "Connected to {} in CodeAny! Send a message anytime to chat.",
                        target_name
                    );
                    let _ = send_notice(client, &ev.account.id, &msg.chat_id, &reply).await;
                } else {
                    let _ = send_notice(
                        client,
                        &ev.account.id,
                        &msg.chat_id,
                        "This pairing link has expired or was already used. Generate a fresh pairing link in CodeAny Settings → Integrations → IM Channels.",
                    )
                    .await;
                }
                let _ = client.ack_event(&ev.id).await;
                return;
            }

            // Enforce owner-only access control.
            if binding.owner_only && !is_sender_authorized(&ev.account.channel, &binding, &msg.sender) {
                if ev.account.channel == "telegram" && msg.chat_type == "dm" {
                    let _ = send_notice(
                        client,
                        &ev.account.id,
                        &msg.chat_id,
                        "This bot is restricted to its paired owner. Open the pairing link (or paste it here) from this bot's IM Channels panel in CodeAny.",
                    )
                    .await;
                }
                let _ = client.ack_event(&ev.id).await;
                return;
            }

            imc::record_last_chat(&ev.account.id, &msg.chat_id);

            // Download any inbound attachments so the agent can view/read them locally.
            let mut local_files = Vec::new();
            for m in &msg.media {
                if let Some(path) = download_inbound_media(client, &ev.account.id, m).await {
                    local_files.push(path);
                }
            }

            let text = msg.text.trim().to_string();
            if text.is_empty() && local_files.is_empty() {
                let _ = client.ack_event(&ev.id).await;
                return;
            }

            // Locate or create the CodeAny thread for this bot or group.
            let thread_id = resolve_or_open_thread(engine, &binding.target_kind, &binding.target_id);
            let Some(thread_id) = thread_id else {
                let _ = send_notice(
                    client,
                    &ev.account.id,
                    &msg.chat_id,
                    "The linked CodeAny Bot or Group no longer exists. Please re-bind it in CodeAny Settings → Integrations → IM Channels.",
                )
                .await;
                let _ = client.ack_event(&ev.id).await;
                return;
            };

            // Remember the reply destination and kick off typing indicator.
            ACTIVE_ROUTES
                .lock()
                .unwrap()
                .insert(thread_id, (ev.account.id.clone(), msg.chat_id.clone()));
            start_typing(client.clone(), ev.account.id.clone(), msg.chat_id.clone());

            let mut user_msg = UserMessage {
                text,
                images: local_files,
                im_source: Some(ImSource {
                    channel: ev.account.channel.clone(),
                    account_id: ev.account.id.clone(),
                    chat_id: msg.chat_id.clone(),
                    sender_name: msg.sender.display_name(),
                }),
                ..Default::default()
            };
            if user_msg.text.is_empty() && !user_msg.images.is_empty() {
                user_msg.text = String::new();
            }

            // Dispatch into CodeAny's hub so the turn runs locally and syncs to
            // desktop/mobile identically to a locally typed message.
            let _ = engine.update(|e, cx| e.send_to_group(thread_id, user_msg, cx));

            // Ack immediately once queued into CodeAny's engine so follow-up
            // messages are not blocked while a long coding turn runs.
            let _ = client.ack_event(&ev.id).await;
        }
        _ => {
            let _ = client.ack_event(&ev.id).await;
        }
    }
}

fn is_sender_authorized(channel: &str, binding: &imc::Binding, sender: &imc::EventSender) -> bool {
    match channel {
        "wechat" => sender.is_owner,
        "telegram" => binding.allowed_senders.iter().any(|s| s == &sender.id),
        _ => sender.is_owner || binding.allowed_senders.iter().any(|s| s == &sender.id),
    }
}

fn resolve_target_name(engine: &rt::Model<Engine>, target_kind: &str, target_id: &str) -> String {
    engine.update(|e, _| {
        let shared = e.shared();
        let s = shared.borrow();
        if target_kind == "group" {
            s.store
                .group(target_id)
                .map(|g| g.name.clone())
                .unwrap_or_else(|| "Group".into())
        } else {
            s.store
                .bot(target_id)
                .map(|b| b.name.clone())
                .unwrap_or_else(|| "Bot".into())
        }
    })
}

fn resolve_or_open_thread(engine: &rt::Model<Engine>, target_kind: &str, target_id: &str) -> Option<u64> {
    if target_kind == "group" {
        engine.update(|e, _| {
            let shared = e.shared();
            let s = shared.borrow();
            s.store
                .threads
                .iter()
                .find(|t| {
                    t.machine.is_none()
                        && t.is_group_chat()
                        && t.group.as_ref().and_then(|c| c.group.as_deref()) == Some(target_id)
                })
                .map(|t| t.id)
        })
    } else {
        engine.update(|e, cx| e.bot_chat(target_id, cx))
    }
}

async fn download_inbound_media(client: &Client, account_id: &str, m: &EventMediaRef) -> Option<PathBuf> {
    let (bytes, content_type, header_name) = client.download_media(&m.id).await.ok()?;
    let dir = crate::paths::home().join("images").join("im").join(sanitize_segment(account_id));
    let _ = std::fs::create_dir_all(&dir);

    let raw_name = if !m.filename.trim().is_empty() {
        m.filename.trim().to_string()
    } else if !header_name.trim().is_empty() {
        header_name.trim().to_string()
    } else {
        let ext = ext_for_mime(&content_type, &m.kind);
        format!("{}.{ext}", m.id)
    };
    let safe_name = sanitize_filename(&raw_name);
    let dest = dir.join(format!("{}_{}", m.id, safe_name));
    std::fs::write(&dest, &bytes).ok()?;
    Some(dest)
}

fn sanitize_segment(s: &str) -> String {
    let clean: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' })
        .collect();
    if clean.is_empty() { "default".into() } else { clean }
}

fn sanitize_filename(name: &str) -> String {
    let base = std::path::Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let clean: String = base
        .chars()
        .map(|c| if c.is_ascii_control() || matches!(c, '/' | '\\' | ':' | '*') { '_' } else { c })
        .collect();
    if clean.is_empty() { "file".into() } else { clean }
}

fn ext_for_mime(ct: &str, kind: &str) -> &'static str {
    let ct = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match ct.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "application/pdf" => "pdf",
        "video/mp4" => "mp4",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "text/plain" => "txt",
        _ => match kind {
            "image" => "png",
            "video" => "mp4",
            "audio" => "ogg",
            _ => "bin",
        },
    }
}

fn start_typing(client: Client, account_id: String, chat_id: String) {
    let key = (account_id.clone(), chat_id.clone());
    let cancel = CancellationToken::new();
    {
        let mut map = TYPING_TOKENS.lock().unwrap();
        if let Some(prev) = map.insert(key.clone(), cancel.clone()) {
            prev.cancel();
        }
    }
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + TYPING_MAX_DURATION;
        loop {
            let _ = client.send_typing(&account_id, &chat_id).await;
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(TYPING_INTERVAL) => {
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                }
            }
        }
        let mut map = TYPING_TOKENS.lock().unwrap();
        if map.get(&key).is_some_and(|tok| tok.is_cancelled() || std::ptr::eq(tok, &cancel)) {
            map.remove(&key);
        }
    });
}

fn stop_typing(account_id: &str, chat_id: &str) {
    let key = (account_id.to_string(), chat_id.to_string());
    if let Some(tok) = TYPING_TOKENS.lock().unwrap().remove(&key) {
        tok.cancel();
    }
}

async fn handle_outbound_reply(reply: OutboundReply) {
    let cfg = imc::load_config();
    if !cfg.enabled {
        return;
    }

    // Route strictly back to the single IM channel/chat that originated this
    // turn (never fan out to other IM channels bound to the same Bot/Group).
    let Some((account_id, chat_id)) = ACTIVE_ROUTES.lock().unwrap().get(&reply.thread_id).cloned() else {
        return;
    };
    if !cfg
        .binding_for_account(&account_id)
        .is_some_and(|b| b.enabled && b.target_kind == reply.target_kind && b.target_id == reply.target_id)
    {
        return;
    }

    let Ok(client) = imc::ensure_running().await else {
        return;
    };

    let text = format_outbound_text(&reply);
    let media: Vec<imc::OutboundMedia> = reply
        .images
        .iter()
        .take(10)
        .filter_map(|p| imc::encode_outbound_file(p))
        .collect();
    if text.trim().is_empty() && media.is_empty() {
        return;
    }

    stop_typing(&account_id, &chat_id);
    let req = SendMessageReq {
        account_id: account_id.clone(),
        chat_id: chat_id.clone(),
        text,
        format: "markdown".into(),
        media,
    };
    if let Err(err) = client.send_message(&req).await {
        eprintln!("codeany[im_bridge]: failed sending reply to {account_id}/{chat_id}: {err:#}");
    }
}

pub(crate) fn format_outbound_text(reply: &OutboundReply) -> String {
    let degraded = crate::ui_cards::degrade_ui_cards_to_markdown(reply.text.trim());
    let mut text = degraded.trim().replace(bots::BUBBLE_SPLIT, "<|split|>");
    if text.is_empty() {
        return text;
    }
    if reply.error {
        text = format!("⚠️ {text}");
    }
    if reply.is_group && !reply.bot_name.trim().is_empty() {
        text = format!("**{}**:\n{text}", reply.bot_name.trim());
    }
    text
}

async fn send_notice(client: &Client, account_id: &str, chat_id: &str, text: &str) -> anyhow::Result<()> {
    let _ = client
        .send_message(&SendMessageReq {
            account_id: account_id.to_string(),
            chat_id: chat_id.to_string(),
            text: text.to_string(),
            format: "plain".into(),
            media: Vec::new(),
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bubble_split_and_prefixes_group_sender() {
        let reply = OutboundReply {
            thread_id: 1,
            target_kind: "group".into(),
            target_id: "grp_1".into(),
            bot_name: "UX Bot".into(),
            is_group: true,
            text: "First thought\n<bubble/>\nSecond thought".into(),
            images: Vec::new(),
            error: false,
        };
        assert_eq!(
            format_outbound_text(&reply),
            "**UX Bot**:\nFirst thought\n<|split|>\nSecond thought"
        );
    }

    #[test]
    fn enforces_channel_authorization() {
        let wechat_binding = imc::Binding {
            account_id: "acc_w".into(),
            channel: "wechat".into(),
            label: "wx".into(),
            target_id: "bot_1".into(),
            target_kind: "bot".into(),
            owner_only: true,
            allowed_senders: Vec::new(),
            enabled: true,
            created_at: 0,
        };
        assert!(is_sender_authorized(
            "wechat",
            &wechat_binding,
            &imc::EventSender { id: "u1".into(), is_owner: true, ..Default::default() }
        ));
        assert!(!is_sender_authorized(
            "wechat",
            &wechat_binding,
            &imc::EventSender { id: "u2".into(), is_owner: false, ..Default::default() }
        ));

        let tg_binding = imc::Binding {
            account_id: "acc_t".into(),
            channel: "telegram".into(),
            label: "@bot".into(),
            target_id: "bot_1".into(),
            target_kind: "bot".into(),
            owner_only: true,
            allowed_senders: vec!["42".into()],
            enabled: true,
            created_at: 0,
        };
        assert!(is_sender_authorized(
            "telegram",
            &tg_binding,
            &imc::EventSender { id: "42".into(), ..Default::default() }
        ));
        assert!(!is_sender_authorized(
            "telegram",
            &tg_binding,
            &imc::EventSender { id: "99".into(), ..Default::default() }
        ));
    }
}
