//! Bots: agents with a name, a face and standing instructions, to talk to
//! one to one or several at once in a group chat.
//!
//! A bot's private chat is an ordinary thread that names the bot
//! (`Thread::bot`); the bot's instructions open each of its agent sessions.
//! A group ([`Group`]) is kept like a bot: who is in it, what it is for,
//! its rules, and a profile, memory and workspace under `groups/<id>`. Its
//! chat is a thread of its own (`Thread::group`, a [`Chat`] naming the
//! group) that runs no agent: it keeps the messages, and each bot in it
//! works in a hidden member thread (`Thread::member_of`), whose turns read
//! the new messages and whose answers are posted back to the chat. A
//! member thread grown large or gone cold gives way to a fresh one.
//!
//! A bot's private chat is built the same way, as a group of one: the
//! chat the user sees (`Thread::bot` and `Thread::group`) keeps the
//! messages, and the bot works in hidden topic threads, one at a time. A
//! new topic, with a fresh context, starts when the old one has grown
//! large or gone cold, or when the bot asks for one with [`NEW_TOPIC`];
//! the transcripts of the topics before stay for it to look back through.

use std::{collections::HashMap, path::PathBuf};

#[cfg(feature = "app")]
use gpui_kit::component::ActiveTheme as _;
#[cfg(feature = "app")]
use gpui_kit::*;
use agl::protocol::AgentInfo;
use serde::{Deserialize, Serialize};

/// How many bots a group chat holds, at least and at most.
pub const GROUP_MIN: usize = 2;
pub const GROUP_MAX: usize = 6;

/// How many replies bots may trigger in each other, by mentioning one
/// another, after one message of the user's: so two bots cannot talk forever.
pub const MAX_BOT_HOPS: u32 = agc_core::DEFAULT_MAX_HOPS;

/// What a bot answers in a group when it has nothing to add.
#[allow(dead_code)]
pub const PASS: &str = agc_core::PASS_TOKEN;

pub use agc_core::{DispatchOrder, RoutingMode};

/// Backing cloud runtime for an imported cloud agent bot (read-only locally).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudAgent {
    /// Cloud provider slug, e.g. `"fastclaw"`.
    pub provider: String,
    /// Remote agent identifier on the cloud provider (e.g. `"agt_..."`).
    pub agent_id: String,
    /// Normalized server origin this agent was imported from.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Bot {
    pub id: String,
    pub name: String,
    /// A built-in mascot (`mascot:<shape>:<color>`) or an emoji.
    pub avatar: String,
    /// One line on what it is for, shown under its name and to the other
    /// bots of a group.
    #[serde(default)]
    pub description: String,
    /// What it is told at the start of each session: its role, its manner.
    #[serde(default)]
    pub instructions: String,
    /// Empty until an enabled local agent is available.
    pub agent: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    pub access: String,
    /// The folder it works in; `None`: a folder of each chat's own.
    #[serde(default)]
    pub folder: Option<PathBuf>,
    /// The workspace it belongs to, as projects and chats do; `None`: its
    /// device's first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The device this bot lives on; `None` when it lives here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Backing cloud agent when imported from a cloud provider (e.g. FastClaw).
    /// Cloud bots are managed remotely and cannot be edited locally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<CloudAgent>,
    pub created_at: u64,
}

impl Bot {
    pub fn new(name: String, avatar: String, agent: String, access: String) -> Self {
        Self {
            id: crate::ids::new(crate::ids::BOT),
            name,
            avatar,
            description: String::new(),
            instructions: String::new(),
            agent,
            model: None,
            effort: None,
            access,
            folder: None,
            workspace: None,
            device: None,
            cloud: None,
            created_at: crate::threads::now_secs(),
        }
    }

    /// True when this bot is backed by a remote cloud agent (read-only locally).
    pub fn is_cloud(&self) -> bool {
        self.cloud.is_some()
    }

    /// True when this bot is backed by FastClaw Cloud Agent.
    pub fn is_fastclaw(&self) -> bool {
        self.cloud
            .as_ref()
            .is_some_and(|c| c.provider == crate::fastclaw::PROVIDER)
    }

    /// True when this bot is backed by Grok Bot (Webhook relay).
    pub fn is_grok_bot(&self) -> bool {
        self.cloud
            .as_ref()
            .is_some_and(|c| c.provider == crate::grok_bot::PROVIDER)
    }

    /// Cloud provider slug, if backed by a cloud runtime.
    pub fn cloud_provider(&self) -> Option<&str> {
        self.cloud.as_ref().map(|c| c.provider.as_str())
    }

    /// The remote cloud agent identifier, if backed by a cloud provider.
    pub fn cloud_agent_id(&self) -> Option<&str> {
        self.cloud.as_ref().map(|c| c.agent_id.as_str())
    }

    /// The handle others mention it by.
    pub fn handle(&self) -> String {
        format!("@{}", self.name)
    }
}

/// Whether `agent` names a remote cloud bot provider (no local CLI required).
pub fn is_cloud_provider(agent: &str) -> bool {
    matches!(agent, crate::fastclaw::PROVIDER | crate::grok_bot::PROVIDER)
}

/// The opening greeting a bot sends in a new private chat.
pub fn greeting(bot: &Bot) -> String {
    let description = bot
        .description
        .trim()
        .trim_end_matches(['.', '。', '!', '！', ';', '；'])
        .trim();
    if description.is_empty() {
        crate::i18n::tf("Hi! I'm {name}. How can I help you today?", &[("name", bot.name.clone())])
    } else {
        crate::i18n::tf(
            "Hi! I'm {name} — {description}. How can I help you today?",
            &[("name", bot.name.clone()), ("description", description.to_string())],
        )
    }
}

/// A local agent a new bot can use, preferring the user's current agent.
pub(crate) fn available_agent<'a>(agents: &'a [AgentInfo], enabled: &[String], preferred: Option<&str>) -> Option<&'a AgentInfo> {
    agents.iter()
        .filter(|agent| agent.available && enabled.contains(&agent.id))
        .min_by_key(|agent| Some(agent.id.as_str()) != preferred)
}

/// A group of bots: who is in it, what it is for and how they work
/// together. Its chat is a thread whose [`Chat`] names it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
    /// One line on what it is for.
    #[serde(default)]
    pub description: String,
    /// How its bots work together (who leads, who does what, how they
    /// answer): told to each at the start of its sessions in the group.
    #[serde(default)]
    pub rules: String,
    /// Its bots, by id, in the order they were added.
    pub bots: Vec<String>,
    /// How unmentioned user messages are coordinated in this group.
    /// CodeAny always uses `RoutingMode::Auto` (per-turn dynamic planning in `agc-core`),
    /// ignoring any legacy static values saved before Auto mode was introduced.
    #[serde(skip)]
    pub routing_mode: RoutingMode,
    /// Turn dispatch order (`DispatchOrder::Auto` selects Sequential vs Parallel per message).
    #[serde(skip)]
    pub dispatch_order: DispatchOrder,
    /// Optional lead/coordinator bot id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_bot: Option<String>,
    /// The folder its bots share; `None`: its own workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<PathBuf>,
    /// The device this group lives on; `None` when it lives here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub created_at: u64,
}

impl Group {
    pub fn new(name: String, bots: Vec<String>, folder: Option<PathBuf>) -> Self {
        Self {
            id: crate::ids::new(crate::ids::GROUP),
            name,
            description: String::new(),
            rules: String::new(),
            lead_bot: bots.first().cloned(),
            routing_mode: RoutingMode::Auto,
            dispatch_order: DispatchOrder::Auto,
            bots,
            folder,
            device: None,
            created_at: crate::threads::now_secs(),
        }
    }
}

/// A chat of bots, as its thread keeps it: what was said, and how far
/// each bot has read. A group's chat, or a bot's private chat (a chat of
/// one).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Chat {
    /// The group it is the chat of; `None`: a bot's private chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// The bots in it, by id, in the order they were added: the group's.
    pub bots: Vec<String>,
    pub messages: Vec<GroupMessage>,
    /// Each bot's member thread, by bot id.
    #[serde(default)]
    pub members: HashMap<String, u64>,
    /// How many of `messages` each bot has been given, by bot id.
    #[serde(default)]
    pub seen: HashMap<String, usize>,
    /// The folder its bots work in, the group's or the bot's; `None`: the
    /// group's or bot's own workspace (`Thread::chat_workspace`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<PathBuf>,
    /// A private chat's topics, oldest first: each a thread of the bot's,
    /// with a context of its own. The last is the one its messages go to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<Topic>,
    /// The bot asked for its next message to start a new topic.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub new_topic: bool,
    /// Last bot that asked the user a direct clarifying question (used by AGC sticky routing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_question_by: Option<String>,
}

/// A topic of a bot's private chat.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Topic {
    /// The hidden thread the bot works in for it.
    pub thread: u64,
    /// The first of the chat's messages it took.
    pub from: usize,
}

/// Who sent a private peer message into a bot's 1-on-1 chat (another bot/agent rather than the user).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSender {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
}

/// A private agent-to-agent message exchange initiated during a bot's turn,
/// rendered as a collapsible DouChat-style card in both private and group chats.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerExchange {
    pub id: String,
    pub from_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_bot_id: Option<String>,
    pub to_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_avatar: Option<String>,
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Target bot's 1-on-1 chat thread id so the UI can link directly to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_chat_id: Option<u64>,
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupMessage {
    /// The bot that wrote it; `None` is the user (or another bot via `peer_from`).
    pub from: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<PathBuf>,
    pub at: u64,
    /// The bot could not answer: `text` says why.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub error: bool,
    /// The thread the bot wrote it in, for its work to be looked at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<u64>,
    /// Absolute item range in the member transcript when the bot performed a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<std::ops::Range<usize>>,
    /// The scheduled task that sent it, by id: a run of it, in the user's place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// Present when another bot/agent privately sent this message into this bot's chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_from: Option<PeerSender>,
    /// Private peer exchanges initiated by this bot while producing this reply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_messages: Vec<PeerExchange>,
}

impl GroupMessage {
    pub fn user(text: String, images: Vec<PathBuf>) -> Self {
        Self {
            from: None,
            text,
            images,
            at: crate::threads::now_secs(),
            error: false,
            thread: None,
            work: None,
            task: None,
            peer_from: None,
            direct_messages: Vec::new(),
        }
    }

    pub fn from_peer(peer: PeerSender, text: String) -> Self {
        Self {
            from: None,
            text,
            images: Vec::new(),
            at: crate::threads::now_secs(),
            error: false,
            thread: None,
            work: None,
            task: None,
            peer_from: Some(peer),
            direct_messages: Vec::new(),
        }
    }

    pub fn work_only(&self) -> bool {
        self.from.is_some()
            && self.text.is_empty()
            && self.direct_messages.is_empty()
            && self.work.as_ref().is_some_and(|r| !r.is_empty())
    }

    pub fn bot(bot: &str, text: String, error: bool) -> Self {
        Self {
            from: Some(bot.to_string()),
            text,
            images: Vec::new(),
            at: crate::threads::now_secs(),
            error,
            thread: None,
            work: None,
            task: None,
            peer_from: None,
            direct_messages: Vec::new(),
        }
    }
}

/// Convert a CodeAny [`Bot`] into an [`agc_core::Member`].
pub fn to_agc_member(bot: &Bot, is_lead: bool) -> agc_core::Member {
    agc_core::Member::new(bot.id.clone(), bot.name.clone())
        .with_description(bot.description.clone())
        .with_role(if is_lead {
            agc_core::MemberRole::Lead
        } else {
            agc_core::MemberRole::Member
        })
        .with_endpoint(agc_core::AgentEndpoint::Agl {
            agent: bot.agent.clone(),
            model: bot.model.clone(),
            effort: bot.effort.clone(),
            access: bot.access.clone(),
            daemon_url: None,
        })
}

/// Convert a CodeAny [`GroupMessage`] into an [`agc_core::RoomMessage`].
pub fn to_agc_message(msg: &GroupMessage) -> agc_core::RoomMessage {
    let mut out = match &msg.from {
        None => agc_core::RoomMessage::user(msg.text.clone()),
        Some(bot_id) => agc_core::RoomMessage::agent(bot_id.clone(), msg.text.clone(), msg.error),
    };
    out.attachments = msg.images.clone();
    out.at = msg.at;
    out
}

/// Build an [`agc_core::Room`] view from CodeAny's persisted group chat state
/// and live member health table so routing, leader election, hop budgets, and
/// context projection are handled by `agc-core`.
pub fn build_agc_room(
    title: &str,
    group_def: Option<&Group>,
    chat: &Chat,
    members: &[Bot],
    hops_remaining: u32,
    workspace: Option<PathBuf>,
    member_health: &HashMap<String, agc_core::MemberHealth>,
) -> agc_core::Room {
    let routing_mode = group_def.map(|g| g.routing_mode).unwrap_or(RoutingMode::Auto);
    let dispatch_order = group_def.map(|g| g.dispatch_order).unwrap_or(DispatchOrder::Auto);
    let lead_member_id = group_def
        .and_then(|g| g.lead_bot.clone())
        .or_else(|| members.first().map(|b| b.id.clone()));
    let agc_members: Vec<agc_core::Member> = members
        .iter()
        .map(|b| to_agc_member(b, lead_member_id.as_deref() == Some(b.id.as_str())))
        .collect();
    let config = agc_core::RoomConfig {
        routing_mode,
        dispatch_order,
        lead_member_id,
        max_hops: MAX_BOT_HOPS,
        rules: group_def.map(|g| g.rules.clone()).unwrap_or_default(),
        workspace,
        ..Default::default()
    };
    let mut room = agc_core::Room::new(title, agc_members, config);
    room.messages = chat.messages.iter().map(to_agc_message).collect();
    room.seen = chat.seen.clone();
    room.hops_remaining = hops_remaining;
    room.last_question_by = chat.last_question_by.clone();
    room.member_health = member_health.clone();
    room
}

/// The bots `text` mentions by `@name`, of `among`, in the order given.
/// Delegated to `agc-core` so all products share identical mention parsing.
#[allow(dead_code)]
pub fn mentions<'a>(text: &str, among: impl IntoIterator<Item = &'a Bot>) -> Vec<String> {
    let members: Vec<agc_core::Member> = among
        .into_iter()
        .map(|b| to_agc_member(b, false))
        .collect();
    agc_core::parse_mentions(text, &members).member_ids
}

/// Whether a bot's answer in a group means it stays quiet.
pub fn is_pass(text: &str) -> bool {
    agc_core::is_pass(text)
}

/// Where a bot's session is: what its memory notes are for.
pub enum Setting<'a> {
    /// A topic of its private chat, or a thread of its own from before.
    Private,
    /// A group's chat: the group's rules, and what it remembers.
    Group { rules: &'a str, memory: &'a str },
}

/// What opens each session of `bot`'s: who it is, how to behave, what it
/// (and, in a group chat, the group) remembers, and where its earlier
/// conversations are kept.
pub fn persona(bot: &Bot, memory: &str, setting: Setting) -> String {
    let mut text = format!("<codeany-bot>\nYou are \"{}\", a bot the user made in CodeAny.", bot.name);
    if !bot.description.trim().is_empty() {
        text.push_str(&format!(" What you are for: {}", bot.description.trim()));
    }
    if !bot.instructions.trim().is_empty() {
        text.push_str(&format!("\n\nYour instructions:\n{}", bot.instructions.trim()));
    }
    let memory = clip_memory(memory);
    if !memory.is_empty() {
        text.push_str(&format!("\n\nWhat you remember from earlier conversations:\n<memory>\n{memory}\n</memory>"));
    }
    text.push_str("\n\nYou have many conversations with the user, alone and in group chats; each starts fresh. ");
    match setting {
        Setting::Private => text.push_str(&format!(
            "To remember something for all of them (the user's preferences, facts about their work, decisions made), \
             end your reply with {REMEMBER_OPEN}one short note{REMEMBER_CLOSE}, one block per note: \
             CodeAny keeps it and shows it to you in every conversation, and the user does not see the block. \
             Only what will matter later; never secrets."
        )),
        Setting::Group { rules, memory: group } => {
            if !rules.trim().is_empty() {
                text.push_str(&format!("\n\nThe rules of this group chat, for every bot in it:\n<group-rules>\n{}\n</group-rules>\n\n", rules.trim()));
            }
            let group = clip_memory(group);
            if !group.is_empty() {
                text.push_str(&format!("\n\nWhat this group chat remembers:\n<group-memory>\n{group}\n</group-memory>\n\n"));
            }
            text.push_str(&format!(
                "To remember something for this group chat (a decision, an agreement, who does what), \
                 end your reply with {REMEMBER_OPEN}one short note{REMEMBER_CLOSE}, one block per note: \
                 every bot here is shown it in its sessions in this group. Something about the user that matters \
                 in all your conversations goes in {REMEMBER_ME_OPEN}one short note{REMEMBER_CLOSE} instead, for you alone. \
                 The user does not see the blocks. Only what will matter later; never secrets."
            ));
        }
    }
    text.push_str(&format!(
        " Transcripts of your earlier conversations, group chats among them, are in {}: \
         search and read them when the user refers to past work.",
        transcripts_dir(&bot.id).display()
    ));
    text.push_str(&format!(
        "\n\nYour replies appear in a chat-bubble messenger UI. When a reply naturally has a few distinct thoughts or beats, \
         you can place {BUBBLE_SPLIT} on its own line between them so each part renders as its own separate chat bubble \
         (usually 1–3 bubbles; never split inside a code block or list)."
    ));
    text.push_str("\n</codeany-bot>\n\n");
    text
}

/// The newest part of a memory that opens a session.
fn clip_memory(memory: &str) -> String {
    let memory = memory.trim();
    match memory.char_indices().nth(MEMORY_PROMPT_CHARS) {
        // The newest notes are at the end: keep those.
        Some(_) => {
            let skip = memory.chars().count() - MEMORY_PROMPT_CHARS;
            format!("…{}", memory.chars().skip(skip).collect::<String>())
        }
        None => memory.to_string(),
    }
}

/// What a bot puts on its own line to split a reply into separate chat bubbles.
pub const BUBBLE_SPLIT: &str = "<bubble/>";

/// `text` with [`BUBBLE_SPLIT`] markers turned into paragraph breaks (for copy
/// and previews).
pub fn strip_bubble_tags(text: &str) -> String {
    if !text.contains(BUBBLE_SPLIT) {
        return text.to_string();
    }
    split_explicit_bubbles(text)
        .unwrap_or_else(|| vec![text.replace(BUBBLE_SPLIT, "").trim().to_string()])
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Split a bot reply into 1 or more independent messenger bubbles while keeping
/// fenced code blocks, headings, lists and lead-in lines intact.
pub fn split_bubbles(text: &str) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() {
        return Vec::new();
    }
    if let Some(parts) = split_explicit_bubbles(text) {
        return parts;
    }

    // Parse into Markdown blocks separated by blank lines or standalone rules,
    // never splitting inside fenced code blocks (``` or ~~~).
    let mut blocks: Vec<(String, bool)> = Vec::new(); // (content, preceded_by_hr)
    let mut current: Vec<&str> = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut pending_hr = false;
    let mut has_hr = false;

    let flush = |blocks: &mut Vec<(String, bool)>, current: &mut Vec<&str>, pending_hr: &mut bool| {
        if current.is_empty() {
            return;
        }
        let body = current.join("\n");
        let trimmed = body.trim();
        if !trimmed.is_empty() {
            blocks.push((trimmed.to_string(), *pending_hr));
            *pending_hr = false;
        }
        current.clear();
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((ch, len)) = fence {
            current.push(line);
            if is_closing_fence(trimmed, ch, len) {
                fence = None;
            }
            continue;
        }
        if let Some(opening) = opening_fence(trimmed) {
            fence = Some(opening);
            current.push(line);
            continue;
        }
        if is_thematic_break(trimmed) {
            flush(&mut blocks, &mut current, &mut pending_hr);
            if !blocks.is_empty() {
                pending_hr = true;
                has_hr = true;
            }
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut blocks, &mut current, &mut pending_hr);
            continue;
        }
        current.push(line);
    }
    flush(&mut blocks, &mut current, &mut pending_hr);

    if blocks.len() <= 1 {
        return blocks.into_iter().map(|(b, _)| b).collect();
    }

    // If the reply used explicit horizontal rules (`---`), split cleanly on them.
    if has_hr {
        let mut sections: Vec<String> = Vec::new();
        for (block, hr) in blocks {
            if hr || sections.is_empty() {
                sections.push(block);
            } else {
                sections.last_mut().unwrap().push_str("\n\n");
                sections.last_mut().unwrap().push_str(&block);
            }
        }
        return sections;
    }

    // Glue headings and short colon lead-ins onto the following block so they
    // never float alone in a tiny bubble.
    let mut units: Vec<String> = Vec::new();
    let mut i = 0;
    while i < blocks.len() {
        let mut combined = blocks[i].0.clone();
        while i + 1 < blocks.len() && should_glue_with_next(&combined, &blocks[i + 1].0) {
            i += 1;
            combined.push_str("\n\n");
            combined.push_str(&blocks[i].0);
        }
        units.push(combined);
        i += 1;
    }

    const MAX_AUTO_BUBBLES: usize = 4;
    if units.len() <= MAX_AUTO_BUBBLES {
        return units;
    }

    // For longer structured replies, group into at most `MAX_AUTO_BUBBLES`
    // balanced bubbles so chat stays scannable instead of over-fragmented.
    let total_chars: usize = units.iter().map(|u| u.chars().count()).sum();
    let target = (total_chars / MAX_AUTO_BUBBLES).max(1);
    let mut grouped: Vec<String> = Vec::with_capacity(MAX_AUTO_BUBBLES);
    for (idx, unit) in units.into_iter().enumerate() {
        if grouped.is_empty() {
            grouped.push(unit);
            continue;
        }
        let starts_heading = is_heading(&unit);
        let cur_len = grouped.last().unwrap().chars().count();
        if grouped.len() < MAX_AUTO_BUBBLES && (cur_len >= target || (starts_heading && idx > 0 && cur_len >= target / 2)) {
            grouped.push(unit);
        } else {
            let last = grouped.last_mut().unwrap();
            last.push_str("\n\n");
            last.push_str(&unit);
        }
    }
    grouped
}

fn split_explicit_bubbles(text: &str) -> Option<Vec<String>> {
    if !text.contains(BUBBLE_SPLIT) {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut found = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((ch, len)) = fence {
            current.push(line);
            if is_closing_fence(trimmed, ch, len) {
                fence = None;
            }
            continue;
        }
        if let Some(opening) = opening_fence(trimmed) {
            fence = Some(opening);
            current.push(line);
            continue;
        }
        if trimmed == BUBBLE_SPLIT {
            found = true;
            let body = current.join("\n");
            if !body.trim().is_empty() {
                parts.push(body.trim().to_string());
            }
            current.clear();
            continue;
        }
        if line.contains(BUBBLE_SPLIT) {
            found = true;
            let mut pieces = line.split(BUBBLE_SPLIT).peekable();
            while let Some(piece) = pieces.next() {
                if !piece.trim().is_empty() {
                    current.push(piece.trim());
                }
                if pieces.peek().is_some() {
                    let body = current.join("\n");
                    if !body.trim().is_empty() {
                        parts.push(body.trim().to_string());
                    }
                    current.clear();
                }
            }
            continue;
        }
        current.push(line);
    }
    if !found {
        return None;
    }
    let tail = current.join("\n");
    if !tail.trim().is_empty() {
        parts.push(tail.trim().to_string());
    }
    Some(parts)
}

fn opening_fence(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    (count >= 3).then_some((first, count))
}

fn is_closing_fence(trimmed: &str, ch: char, len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    count >= len && trimmed[count..].trim().is_empty()
}

fn is_thematic_break(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let mut chars = trimmed.chars().filter(|c| !c.is_whitespace());
    let Some(first) = chars.next() else { return false };
    if first != '-' && first != '*' && first != '_' {
        return false;
    }
    let mut count = 1usize;
    for c in chars {
        if c != first {
            return false;
        }
        count += 1;
    }
    count >= 3
}

fn is_heading(block: &str) -> bool {
    let trimmed = block.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ')
}

fn is_list_or_code_or_table(block: &str) -> bool {
    let first = block.lines().next().unwrap_or("").trim_start();
    first.starts_with("```")
        || first.starts_with("~~~")
        || first.starts_with("- ")
        || first.starts_with("* ")
        || first.starts_with("+ ")
        || first.starts_with("> ")
        || first.starts_with('|')
        || first
            .split_once(". ")
            .is_some_and(|(num, _)| !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()))
}

fn should_glue_with_next(block: &str, next: &str) -> bool {
    if !block.contains('\n') && is_heading(block) {
        return true;
    }
    let trimmed = block.trim_end();
    (trimmed.ends_with(':') || trimmed.ends_with('：'))
        && trimmed.chars().count() <= 80
        && is_list_or_code_or_table(next)
}

/// What a bot ends a reply with in its private chat to start a new topic
/// with the next message.
pub const NEW_TOPIC: &str = "<new-topic/>";

/// `text` without its [`NEW_TOPIC`] tags, and whether it had one.
pub fn take_new_topic(text: &str) -> (String, bool) {
    if !text.contains(NEW_TOPIC) {
        return (text.to_string(), false);
    }
    (text.replace(NEW_TOPIC, "").trim_end().to_string(), true)
}

/// How many of a chat's last messages a new topic starts with.
const TOPIC_RECAP_MESSAGES: usize = 10;
/// How long each of them may be.
const TOPIC_RECAP_CHARS: usize = 2_000;

/// The last of `earlier` messages, for a new session to go on from, each
/// as `name` calls its writer.
fn recap(earlier: &[GroupMessage], name: impl Fn(&Option<String>) -> String) -> Vec<String> {
    let kept: Vec<&GroupMessage> = earlier.iter().filter(|m| !m.error && !m.work_only()).collect();
    kept[kept.len().saturating_sub(TOPIC_RECAP_MESSAGES)..]
        .iter()
        .map(|m| {
            let text = m.text.trim();
            match text.char_indices().nth(TOPIC_RECAP_CHARS) {
                Some((cut, _)) => format!("{}: {}…", name(&m.from), &text[..cut]),
                None => format!("{}: {text}", name(&m.from)),
            }
        })
        .collect()
}

/// The prompt that gives `me` the user's (or a peer's) `new` messages in its private
/// chat; a new topic also gets the chat's `earlier` messages to go on from.
pub fn chat_prompt(me: &Bot, earlier: &[GroupMessage], new: &[GroupMessage], fresh: bool) -> String {
    let said: Vec<String> = new
        .iter()
        .filter(|m| m.from.is_none())
        .filter_map(|m| {
            let trimmed = m.text.trim();
            if trimmed.is_empty() {
                return None;
            }
            match &m.peer_from {
                Some(peer) => Some(agc_core::build_direct_prompt(&peer.name, &me.name, trimmed, None, None)),
                None => Some(trimmed.to_string()),
            }
        })
        .collect();
    let said = said.join("\n\n");
    if !fresh || me.is_cloud() {
        return said;
    }
    let recap = recap(earlier, |from| (if from.is_some() { "You" } else { "User" }).to_string());
    if recap.is_empty() {
        return said;
    }
    format!(
        "<codeany-chat>\nA new topic of your private chat. The chat's last messages before it, for context:\n<messages>\n{}\n</messages>\n\
         Earlier topics are in {}.\n</codeany-chat>\n\n{said}",
        recap.join("\n\n"),
        transcripts_dir(&me.id).display(),
    )
}

/// How much of a bot's memory opens a session.
const MEMORY_PROMPT_CHARS: usize = 12_000;

pub const REMEMBER_OPEN: &str = "<remember>";
pub const REMEMBER_CLOSE: &str = "</remember>";

pub const REMEMBER_ME_OPEN: &str = "<remember scope=\"me\">";

/// `text` without its `<remember>` blocks, and the notes in them. A block
/// still being written (no end yet) is cut off too.
pub fn take_memories(text: &str) -> (String, Vec<String>) {
    let (shown, mut notes, mine) = take_scoped_memories(text);
    notes.extend(mine);
    (shown, notes)
}

/// `text` without its `<remember>` blocks; the notes in plain ones, and in
/// those for the bot alone (`<remember scope="me">`).
pub fn take_scoped_memories(text: &str) -> (String, Vec<String>, Vec<String>) {
    let mut rest = text;
    let mut shown = String::new();
    let (mut notes, mut mine) = (Vec::new(), Vec::new());
    loop {
        let plain = rest.find(REMEMBER_OPEN).map(|at| (at, REMEMBER_OPEN, false));
        let me = rest.find(REMEMBER_ME_OPEN).map(|at| (at, REMEMBER_ME_OPEN, true));
        let Some((start, open, personal)) = [plain, me].into_iter().flatten().min_by_key(|(at, _, _)| *at) else { break };
        shown.push_str(&rest[..start]);
        let after = &rest[start + open.len()..];
        match after.find(REMEMBER_CLOSE) {
            Some(end) => {
                let note = after[..end].trim();
                if !note.is_empty() {
                    (if personal { &mut mine } else { &mut notes }).push(note.to_string());
                }
                rest = &after[end + REMEMBER_CLOSE.len()..];
            }
            None => rest = "",
        }
    }
    shown.push_str(rest);
    if notes.is_empty() && mine.is_empty() && shown.len() == text.len() {
        return (text.to_string(), notes, mine);
    }
    (shown.trim_end().to_string(), notes, mine)
}

pub fn memory_path(bot: &str) -> std::path::PathBuf {
    crate::paths::bot_profile_dir(bot).join("MEMORY.md")
}

/// Write who `bot` is into its profile: `IDENTITY.md` (its name, face and
/// what it is for) and `SOUL.md` (its instructions). Written from its
/// settings, as they are saved.
pub fn write_profile(bot: &Bot) {
    write_files(&crate::paths::bot_profile_dir(&bot.id), profile_files(bot));
}

/// Write who `group` is into its profile: `IDENTITY.md` (its name, what it
/// is for and its bots, `members` naming them) and `RULES.md`.
pub fn write_group_profile(group: &Group, members: &[Bot]) {
    write_files(&crate::paths::group_profile_dir(&group.id), group_profile_files(group, members));
}

/// Write each of `files` into `dir`, unless it says so already.
fn write_files(dir: &std::path::Path, files: [(&'static str, String); 2]) {
    let _ = std::fs::create_dir_all(dir);
    for (name, text) in files {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str())
            && let Err(err) = std::fs::write(&path, text)
        {
            eprintln!("codeany: cannot write {}: {err}", path.display());
        }
    }
}

/// A string as YAML reads it: JSON strings are YAML strings too, quotes and all.
fn quote(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_default()
}

/// A file's text: `text` and an end of line, or nothing.
fn body(text: &str) -> String {
    match text.trim() {
        "" => String::new(),
        text => format!("{text}\n"),
    }
}

/// The files of `group`'s profile written from its settings, by name.
fn group_profile_files(group: &Group, members: &[Bot]) -> [(&'static str, String); 2] {
    let mut identity = format!("---\nname: {}\ndescription: {}\nmembers:\n", quote(&group.name), quote(group.description.trim()));
    for id in &group.bots {
        let name = members.iter().find(|b| &b.id == id).map_or("(removed bot)", |b| b.name.as_str());
        identity.push_str(&format!("  - id: {}\n    name: {}\n", quote(id), quote(name)));
    }
    identity.push_str("---\n");
    [("IDENTITY.md", identity), ("RULES.md", body(&group.rules))]
}

/// The files of `bot`'s profile written from its settings, by name.
fn profile_files(bot: &Bot) -> [(&'static str, String); 2] {
    let identity = format!(
        "---\nname: {}\navatar: {}\ndescription: {}\n---\n",
        quote(&bot.name),
        quote(&bot.avatar),
        quote(bot.description.trim()),
    );
    [("IDENTITY.md", identity), ("SOUL.md", body(&bot.instructions))]
}

/// What group `id` remembers is kept here.
pub fn group_memory_path(id: &str) -> std::path::PathBuf {
    crate::paths::group_profile_dir(id).join("MEMORY.md")
}

pub fn transcripts_dir(bot: &str) -> std::path::PathBuf {
    crate::paths::bot_dir(bot).join("transcripts")
}

/// What bot `bot` remembers.
pub fn read_memory(bot: &str) -> String {
    read_memory_at(&memory_path(bot))
}

pub fn read_memory_at(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn write_memory_at(path: &std::path::Path, text: &str) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(err) = std::fs::write(&path, text) {
        eprintln!("codeany: cannot write {}: {err}", path.display());
    }
}

/// Add `notes` to what bot `bot` remembers, each a dated line.
pub fn remember(bot: &str, notes: &[String]) {
    remember_at(&memory_path(bot), notes);
}

/// Add `notes` to the memory kept at `path`, each a dated line.
pub fn remember_at(path: &std::path::Path, notes: &[String]) {
    if notes.is_empty() {
        return;
    }
    let mut memory = read_memory_at(path);
    if memory.trim().is_empty() {
        memory = "# Memory\n\n".into();
    } else if !memory.ends_with('\n') {
        memory.push('\n');
    }
    let date = chrono::Local::now().format("%Y-%m-%d");
    for note in notes {
        let line = note.split_whitespace().collect::<Vec<_>>().join(" ");
        // Said again: once is enough.
        if memory.lines().any(|l| l.ends_with(&line)) {
            continue;
        }
        memory.push_str(&format!("- {date}: {line}\n"));
    }
    write_memory_at(path, &memory);
}

/// A conversation as Markdown, for the transcripts a bot can look back
/// through: who said what, without the work in between.
pub fn transcript(title: &str, started: u64, lines: &[(String, String)]) -> String {
    let date = chrono::DateTime::from_timestamp(started as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default();
    let mut text = format!("# {title}\n\nStarted {date}\n");
    for (who, said) in lines {
        text.push_str(&format!("\n## {who}\n\n{}\n", said.trim()));
    }
    text
}

/// Write `text` as transcript `name` of bot `bot`.
pub fn save_transcript(bot: &str, name: &str, text: &str) {
    let dir = transcripts_dir(bot);
    let _ = std::fs::create_dir_all(&dir);
    if let Err(err) = std::fs::write(dir.join(format!("{name}.md")), text) {
        eprintln!("codeany: cannot write a transcript of {bot}: {err}");
    }
}

/// A transcript's file name: when its conversation started, then its id.
pub fn transcript_name(prefix: &str, id: u64, started: u64) -> String {
    let date = chrono::DateTime::from_timestamp(started as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    format!("{date}-{prefix}{id}")
}

/// Build a group prompt via `agc-core`, injecting Acting Lead `<agc-plan>`
/// scheduling instructions (when `can_plan`), member availability status,
/// peer direct-messaging tools (`list_peers` / `ask_peer`), group rules,
/// incremental unread messages, and the `[PASS]` silence protocol.
#[allow(clippy::too_many_arguments)]
pub fn group_prompt_with_agc(
    title: &str,
    group_def: Option<&Group>,
    me: &Bot,
    bots: &[&Bot],
    earlier: &[GroupMessage],
    messages: &[GroupMessage],
    addressed: bool,
    can_plan: bool,
    member_health: &HashMap<String, agc_core::MemberHealth>,
    folder: &std::path::Path,
) -> String {
    let routing_mode = group_def.map(|g| g.routing_mode).unwrap_or(RoutingMode::Auto);
    let lead_id = group_def
        .and_then(|g| g.lead_bot.clone())
        .or_else(|| bots.first().map(|b| b.id.clone()));
    let agc_members: Vec<agc_core::Member> = bots
        .iter()
        .map(|b| to_agc_member(b, lead_id.as_deref() == Some(b.id.as_str())))
        .collect();
    let agc_me = to_agc_member(me, lead_id.as_deref() == Some(me.id.as_str()));
    let agc_earlier: Vec<agc_core::RoomMessage> = earlier.iter().map(to_agc_message).collect();
    let agc_new: Vec<agc_core::RoomMessage> = messages.iter().map(to_agc_message).collect();
    let rules = group_def.map(|g| g.rules.as_str()).unwrap_or("");

    agc_core::build_group_prompt(&agc_core::GroupPromptOptions {
        room_name: title,
        routing_mode,
        me: &agc_me,
        members: &agc_members,
        lead_member_id: lead_id.as_deref(),
        earlier: &agc_earlier,
        new_messages: &agc_new,
        addressed,
        can_plan,
        member_health: Some(member_health),
        now_secs: agc_core::now_secs(),
        rules,
        workspace: Some(folder),
        direct_messaging_available: true,
    })
}

/// The prompt that gives `me` a group's messages from `from` on: who is
/// there, what was said since it last took part, and how to answer.
#[allow(dead_code)]
pub fn group_prompt(
    title: &str,
    me: &Bot,
    bots: &[&Bot],
    earlier: &[GroupMessage],
    messages: &[GroupMessage],
    mentioned: bool,
    folder: &std::path::Path,
) -> String {
    let name_of = |id: &Option<String>| match id {
        None => "User".to_string(),
        Some(id) => bots.iter().find(|b| &b.id == id).map(|b| b.handle()).unwrap_or_else(|| "@(removed bot)".into()),
    };
    let others: Vec<String> = bots
        .iter()
        .filter(|b| b.id != me.id)
        .map(|b| {
            if b.description.trim().is_empty() {
                b.handle()
            } else {
                format!("{} ({})", b.handle(), b.description.trim())
            }
        })
        .collect();
    let mut transcript = Vec::new();
    // Not its own words, which it knows, nor the errors of others' turns.
    for message in messages.iter().filter(|m| !m.error && m.from.as_deref() != Some(me.id.as_str())) {
        let mut line = format!("{}: {}", name_of(&message.from), message.text.trim());
        for image in &message.images {
            line.push_str(&format!("\n[attached: {}]", image.display()));
        }
        transcript.push(line);
    }
    let mut text = format!(
        "<codeany-group>\nThis is the group chat \"{title}\". In it: the user, you ({}), and {}.\n{}\
         New messages since you last spoke:\n<messages>\n{}\n</messages>\n\n\
         Reply as your next message in the group: it is posted as yours, so write it directly, with no name in front. \
         To hand work to another bot or ask it something, mention it by its @name; it answers after you. \
         Mention a bot only when you need it to act.\n\n\
         Every bot here works in the same folder, {}: what one writes there the others can read and build on. \
         Others may be working in it at the same time, so keep to the files your task needs, \
         and say in your reply which files you made or changed.",
        me.handle(),
        if others.is_empty() { "no other bots".to_string() } else { others.join(", ") },
        {
            // A fresh session of the bot's: what was said before, to go on from.
            let earlier = recap(earlier, |from| if from.as_deref() == Some(me.id.as_str()) { "You".to_string() } else { name_of(from) });
            if earlier.is_empty() {
                String::new()
            } else {
                format!("You are picking up in a fresh session. The messages before, for context:\n<earlier>\n{}\n</earlier>\n", earlier.join("\n\n"))
            }
        },
        transcript.join("\n\n"),
        folder.display(),
    );
    if !mentioned {
        text.push_str(&format!(
            " Nobody addressed you by name: if you have nothing useful to add, reply with exactly {PASS} and nothing else."
        ));
    }
    text.push_str("\n</codeany-group>");
    text
}

/// A lively bouncing + wiggling bot avatar shown while the bot is actively
/// working on a reply.
#[cfg(feature = "app")]
pub fn working_avatar(face: &str, seed: &str, size: Pixels, anim_id: impl Into<ElementId>, cx: &App) -> AnyElement {
    let dark = cx.theme().is_dark();
    let mascot = crate::bot_avatars::parse(face);
    let anim_id = anim_id.into();
    let box_w = size + px(4.);
    let box_h = size + px(6.);

    // Quantized tilt frames (-12°..+12° in 4° steps = 7 cached SVGs max per bot).
    const TILT_STEPS: [i8; 7] = [-12, -8, -4, 0, 4, 8, 12];

    let animated: AnyElement = if let Some((shape, color)) = mascot {
        div()
            .flex()
            .items_center()
            .justify_center()
            .with_animation(
                anim_id,
                Animation::new(std::time::Duration::from_millis(1200)).repeat(),
                move |el, delta| {
                    let phase = delta * std::f32::consts::TAU;
                    // Two playful gentle hops per cycle + continuous head wiggle.
                    let hop = phase.sin().abs();
                    let lift = hop.powf(0.85) * 4.5;
                    let sway = phase.cos() * 1.4;
                    let raw_deg = (phase.sin() * 12.0).round() as i8;
                    let deg = TILT_STEPS
                        .into_iter()
                        .min_by_key(|step| (step - raw_deg).abs())
                        .unwrap_or(0);
                    let image = crate::bot_avatars::image(
                        shape,
                        color,
                        crate::bot_avatars::AvatarStyle::Tilted { dark, deg },
                    );
                    el.size(size)
                        .mb(px(lift))
                        .ml(px(sway))
                        .child(img(image).size(size).object_fit(ObjectFit::Contain))
                },
            )
            .into_any_element()
    } else {
        let icon = avatar(face, seed, size, cx);
        div()
            .flex()
            .items_center()
            .justify_center()
            .child(icon)
            .with_animation(
                anim_id,
                Animation::new(std::time::Duration::from_millis(1200)).repeat(),
                move |el, delta| {
                    let phase = delta * std::f32::consts::TAU;
                    let lift = phase.sin().abs().powf(0.85) * 4.5;
                    let sway = phase.cos() * 1.4;
                    el.mb(px(lift)).ml(px(sway))
                },
            )
            .into_any_element()
    };

    div()
        .w(box_w)
        .h(box_h)
        .flex_none()
        .flex()
        .items_end()
        .justify_center()
        .child(animated)
        .into_any_element()
}

/// A bot's face: its built-in mascot avatar, or its legacy emoji on a tinted disc of `size`.
#[cfg(feature = "app")]
pub fn avatar(face: &str, seed: &str, size: Pixels, cx: &App) -> Div {
    let theme = cx.theme();
    if let Some((shape, color)) = crate::bot_avatars::parse(face) {
        let image = crate::bot_avatars::image(
            shape,
            color,
            crate::bot_avatars::AvatarStyle::Compact { dark: theme.is_dark() },
        );
        return div()
            .size(size)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(img(image).size(size).object_fit(ObjectFit::Contain));
    }
    let hue = seed.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)) % 360;
    let tint = hsla(hue as f32 / 360., 0.55, if theme.is_dark() { 0.32 } else { 0.86 }, 1.);
    div()
        .size(size)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(tint)
        .text_size(size * 0.58)
        .line_height(size)
        .child(SharedString::from(face.to_string()))
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui's `test` attribute would shadow the standard one.
    use super::{
        BUBBLE_SPLIT, Bot, Group, GroupMessage, NEW_TOPIC, PASS, chat_prompt, greeting, group_prompt,
        group_profile_files, is_pass, mentions, profile_files, split_bubbles, strip_bubble_tags,
        take_memories, take_new_topic, take_scoped_memories,
    };

    #[test]
    fn bubble_splitting_respects_tags_code_blocks_and_lists() {
        // Explicit <bubble/> markers split cleanly.
        let explicit = format!("先去查一下。\n{BUBBLE_SPLIT}\n查到了，结果如下。");
        assert_eq!(split_bubbles(&explicit), vec!["先去查一下。", "查到了，结果如下。"]);
        assert_eq!(strip_bubble_tags(&explicit), "先去查一下。\n\n查到了，结果如下。");

        // Paragraph breaks split naturally without breaking fenced code blocks.
        let with_code = "先给你一个示例：\n\n```rust\nfn main() {\n\n    println!(\"hi\");\n}\n```\n\n这段代码可以直接运行。";
        assert_eq!(
            split_bubbles(with_code),
            vec![
                "先给你一个示例：\n\n```rust\nfn main() {\n\n    println!(\"hi\");\n}\n```",
                "这段代码可以直接运行。",
            ]
        );

        // Headings stay glued to their following paragraph.
        let with_heading = "## 结论\n\n第一点很关键。\n\n第二点也很重要。";
        assert_eq!(
            split_bubbles(with_heading),
            vec!["## 结论\n\n第一点很关键。", "第二点也很重要。"]
        );

        // Long multi-paragraph replies stay capped at 4 bubbles.
        let long = (1..=8).map(|i| format!("Paragraph {i} with enough text to test grouping.")).collect::<Vec<_>>().join("\n\n");
        let bubbles = split_bubbles(&long);
        assert!(bubbles.len() >= 2 && bubbles.len() <= 4);
    }

    #[test]
    fn greeting_uses_bot_name_and_optional_description() {
        let mut bot = Bot::new("喝水提醒".into(), "🐝".into(), "claude".into(), "edit".into());
        let plain = greeting(&bot);
        assert!(plain.contains("喝水提醒"));
        assert!(!plain.contains("—"));

        bot.description = "  每小时提醒我喝水。  ".into();
        let with_desc = greeting(&bot);
        assert!(with_desc.contains("喝水提醒"));
        assert!(with_desc.contains("每小时提醒我喝水"));
        assert!(!with_desc.contains("。。"));
        assert!(!with_desc.contains("。."));
    }

    #[test]
    fn a_group_profile_says_who_is_in_it_and_its_rules() {
        let ann = Bot::new("Ann".into(), "🦊".into(), "claude".into(), "edit".into());
        let mut group = Group::new("Team".into(), vec![ann.id.clone(), "bot_gone".into()], None);
        group.rules = "Ann leads.".into();
        assert!(group.id.starts_with("grp_"));
        let [(identity_name, identity), (rules_name, rules)] = group_profile_files(&group, &[ann.clone()]);
        assert_eq!((identity_name, rules_name), ("IDENTITY.md", "RULES.md"));
        assert_eq!(
            identity,
            format!(
                "---\nname: \"Team\"\ndescription: \"\"\nmembers:\n  - id: \"{}\"\n    name: \"Ann\"\n  - id: \"bot_gone\"\n    name: \"(removed bot)\"\n---\n",
                ann.id
            )
        );
        assert_eq!(rules, "Ann leads.\n");
    }

    #[test]
    fn a_profile_says_who_the_bot_is() {
        let mut bot = Bot::new("小李 \"Li\"".into(), "🦊".into(), "claude".into(), "edit".into());
        bot.description = "秘书: 日程".into();
        bot.instructions = "  Be brief.  ".into();
        let [(identity_name, identity), (soul_name, soul)] = profile_files(&bot);
        assert_eq!((identity_name, soul_name), ("IDENTITY.md", "SOUL.md"));
        assert_eq!(identity, "---\nname: \"小李 \\\"Li\\\"\"\navatar: \"🦊\"\ndescription: \"秘书: 日程\"\n---\n");
        assert_eq!(soul, "Be brief.\n");
    }

    #[test]
    fn notes_for_the_bot_alone_are_kept_apart() {
        let (shown, shared, mine) =
            take_scoped_memories("Ok.\n<remember>We use pnpm</remember>\n<remember scope=\"me\">User likes tabs</remember>");
        assert_eq!(shown, "Ok.");
        assert_eq!(shared, vec!["We use pnpm".to_string()]);
        assert_eq!(mine, vec!["User likes tabs".to_string()]);
    }

    #[test]
    fn a_fresh_session_in_a_group_gets_the_messages_before() {
        let a = Bot::new("Ann".into(), "🦊".into(), "claude".into(), "edit".into());
        let b = Bot::new("Bob".into(), "🐼".into(), "claude".into(), "edit".into());
        let earlier = vec![GroupMessage::user("plan it".into(), Vec::new()), GroupMessage::bot(&a.id, "planned".into(), false)];
        let new = vec![GroupMessage::user("go".into(), Vec::new())];
        let folder = std::path::Path::new("/tmp/g");
        let prompt = group_prompt("Team", &a, &[&a, &b], &earlier, &new, true, folder);
        assert!(prompt.contains("<earlier>\nUser: plan it\n\nYou: planned\n</earlier>"));
        assert!(!group_prompt("Team", &a, &[&a, &b], &[], &new, true, folder).contains("<earlier>"));
    }

    #[test]
    fn a_new_topic_tag_is_taken_out() {
        assert_eq!(take_new_topic(&format!("Done.\n\n{NEW_TOPIC}")), ("Done.".to_string(), true));
        assert_eq!(take_new_topic("Done."), ("Done.".to_string(), false));
    }

    #[test]
    fn a_topic_gets_the_users_words_and_a_new_one_the_chat_before() {
        let bot = Bot::new("Ann".into(), "🦊".into(), "claude".into(), "edit".into());
        let earlier = vec![
            GroupMessage::user("fix the build".into(), Vec::new()),
            GroupMessage::bot(&bot.id, "fixed".into(), false),
            GroupMessage::bot(&bot.id, "no credit".into(), true),
        ];
        let new = vec![GroupMessage::user("now the docs".into(), Vec::new())];
        assert_eq!(chat_prompt(&bot, &earlier, &new, false), "now the docs");
        let fresh = chat_prompt(&bot, &earlier, &new, true);
        assert!(fresh.contains("User: fix the build\n\nYou: fixed\n</messages>"));
        assert!(!fresh.contains("no credit"));
        assert!(fresh.ends_with("</codeany-chat>\n\nnow the docs"));
        assert_eq!(chat_prompt(&bot, &[], &new, true), "now the docs");
    }

    #[test]
    fn memories_are_taken_out_of_the_answer() {
        let (shown, notes) = take_memories("Done.\n<remember>User likes tabs</remember>\n<remember> Repo uses pnpm </remember>");
        assert_eq!(shown, "Done.");
        assert_eq!(notes, vec!["User likes tabs", "Repo uses pnpm"]);
        // Still streaming: the half-written block stays out of sight.
        assert_eq!(take_memories("Done.\n<remember>User li").0, "Done.");
        assert_eq!(take_memories("plain").0, "plain");
        assert!(take_memories("plain").1.is_empty());
    }

    fn bot(id: &str, name: &str) -> Bot {
        let mut b = Bot::new(name.into(), "🤖".into(), "codex".into(), "full".into());
        b.id = id.into();
        b
    }

    #[test]
    fn mentions_find_bots_by_name_in_order() {
        let bots = [bot("a", "Ann"), bot("b", "Anna"), bot("c", "代码审查")];
        assert_eq!(mentions("@anna and @Ann, then @代码审查 please", &bots), vec!["b", "a", "c"]);
        assert_eq!(mentions("ask @Annie or email ann@x.com", &bots), Vec::<String>::new());
        assert_eq!(mentions("@Ann @Ann", &bots), vec!["a"]);
    }

    #[test]
    fn mentions_take_names_with_spaces() {
        let bots = [bot("a", "Code Reviewer"), bot("b", "Code")];
        assert_eq!(mentions("hey @code reviewer, and @Code.", &bots), vec!["a", "b"]);
    }

    #[test]
    fn auto_routes_bare_name_without_at_sign() {
        let ali = bot("ali", "阿狸");
        let aqiang = bot("aqiang", "阿强");
        let group = Group::new("Team".into(), vec![ali.id.clone(), aqiang.id.clone()], None);
        let chat = super::Chat::default();
        let room = super::build_agc_room(
            "Team",
            Some(&group),
            &chat,
            &[ali, aqiang],
            super::MAX_BOT_HOPS,
            None,
            &std::collections::HashMap::new(),
        );
        let decision = agc_core::Router::route_user_message(&room, &agc_core::RoomMessage::user("阿强可以创建新的 bot 吗"));
        assert_eq!(decision.targets.len(), 1);
        assert_eq!(decision.targets[0].member_id, "aqiang");
        assert_eq!(decision.targets[0].reason, agc_core::RouteReason::NameAddressed);
    }

    #[test]
    fn pass_is_recognized() {
        assert!(is_pass(" [PASS] "));
        assert!(is_pass("`[pass]`"));
        assert!(is_pass(""));
        assert!(!is_pass("[PASS] but also this"));
    }

    #[test]
    fn group_prompt_names_everyone() {
        let a = bot("a", "Ann");
        let mut b = bot("b", "Bo");
        b.description = "tests things".into();
        let messages = vec![
            GroupMessage::user("hi all".into(), Vec::new()),
            GroupMessage::bot("b", "hello".into(), false),
            GroupMessage::bot("b", "boom".into(), true),
            GroupMessage::bot("a", "my own words".into(), false),
        ];
        let folder = std::path::Path::new("/tmp/team");
        let prompt = group_prompt("Team", &a, &[&a, &b], &[], &messages, false, folder);
        assert!(prompt.contains("same folder, /tmp/team"));
        assert!(prompt.contains("you (@Ann)"));
        assert!(prompt.contains("@Bo (tests things)"));
        assert!(prompt.contains("User: hi all\n\n@Bo: hello"));
        assert!(!prompt.contains("boom"));
        assert!(!prompt.contains("my own words"));
        assert!(prompt.contains(PASS));
        assert!(!group_prompt("Team", &a, &[&a, &b], &[], &messages, true, folder).contains(PASS));
    }
}
