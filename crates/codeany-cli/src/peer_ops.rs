//! Peer messaging, bot management, and group chat operations shared by CLI and MCP.

use std::path::PathBuf;

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::thread_cli::{self, Start};

const WAIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PeerContext {
    pub thread: Option<u64>,
    pub from_agent: Option<String>,
    pub depth: u32,
    pub call_chain: Vec<String>,
}

pub fn list_peers_tool(device: Option<&str>) -> Result<String> {
    let mut peers: Vec<Value> = Vec::new();
    if let Ok(resp) = codeany_core::device_cli::call(device, "bots.list", json!({}))
        && let Some(bots) = resp["bots"].as_array()
    {
        for bot in bots {
            peers.push(json!({
                "kind": "bot",
                "id": bot["id"],
                "name": bot["name"],
                "description": bot["description"],
                "agent": bot["agent"],
                "model": bot["model"],
            }));
        }
    }
    let cfg = agl::config::Config::load().unwrap_or_default();
    for def in agl::agents::registry(&cfg) {
        peers.push(json!({
            "kind": "agent",
            "id": def.id,
            "name": def.name,
            "description": format!("Local coding agent ({})", def.name),
        }));
    }
    Ok(serde_json::to_string_pretty(&json!({ "peers": peers }))?)
}

pub fn ask_peer_direct(
    device: Option<&str>,
    target: &str,
    query: &str,
    context: Option<&str>,
    project: Option<std::path::PathBuf>,
    wait: bool,
    source_thread: Option<u64>,
    from_agent: Option<&str>,
) -> Result<String> {
    let opts = PeerContext {
        thread: source_thread,
        from_agent: from_agent.map(str::to_string),
        depth: std::env::var("AGC_DELEGATION_DEPTH").ok().and_then(|v| v.parse().ok()).unwrap_or(0),
        call_chain: std::env::var("AGC_CALL_CHAIN")
            .ok()
            .map(|v| v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect())
            .unwrap_or_default(),
    };
    let mut args = json!({
        "target": target,
        "query": query,
        "wait": wait,
    });
    if let Some(ctx) = context {
        args["context"] = json!(ctx);
    }
    if let Some(proj) = project {
        args["project"] = json!(proj.to_string_lossy());
    }
    ask_peer_tool(device, &args, &opts)
}

pub fn ask_peer_tool(device: Option<&str>, args: &Value, opts: &PeerContext) -> Result<String> {
    let target = args["target"]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow!("target is required"))?;
    let query = args["query"]
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow!("query is required"))?;
    let context = args["context"].as_str().map(str::trim).filter(|v| !v.is_empty());
    let wait = args["wait"].as_bool().unwrap_or(true);
    let project_override = args["project"].as_str().filter(|v| !v.trim().is_empty()).map(std::path::PathBuf::from);

    let from_agent = opts.from_agent.clone().unwrap_or_else(|| "agent".to_string());
    let clean_target = target.trim_start_matches('@');

    // Match against CodeAny bots first, then local built-in agl agents.
    let mut matched_bot_id: Option<String> = None;
    let mut matched_bot_avatar: Option<String> = None;
    let mut resolved_id = clean_target.to_string();
    let mut resolved_name = clean_target.to_string();
    let agent_id: Option<String>;
    let mut model: Option<String> = None;
    let mut access: Option<String> = None;
    let mut project = project_override;

    if let Ok(resp) = codeany_core::device_cli::call(device, "bots.list", json!({}))
        && let Some(bots) = resp["bots"].as_array()
        && let Some(bot) = bots.iter().find(|b| {
            b["id"].as_str().is_some_and(|id| id == clean_target)
                || b["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(clean_target))
        })
    {
        if let Some(id) = bot["id"].as_str() {
            resolved_id = id.to_string();
            matched_bot_id = Some(id.to_string());
        }
        if let Some(name) = bot["name"].as_str() {
            resolved_name = name.to_string();
        }
        matched_bot_avatar = bot["avatar"].as_str().map(str::to_string);
        agent_id = bot["agent"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        model = bot["model"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        access = bot["access"].as_str().filter(|s| !s.is_empty()).map(str::to_string);
        if project.is_none() {
            project = bot["folder"].as_str().filter(|s| !s.is_empty()).map(std::path::PathBuf::from);
        }
    } else if let Some(def) = agl::agents::registry(&agl::config::Config::load().unwrap_or_default())
        .into_iter()
        .find(|d| d.id.eq_ignore_ascii_case(clean_target) || d.name.eq_ignore_ascii_case(clean_target))
    {
        resolved_id = def.id;
        resolved_name = def.name;
        agent_id = Some(resolved_id.clone());
    } else {
        agent_id = Some(clean_target.to_string());
    }

    // Enforce AGC cycle & depth protection before dispatching the peer message.
    let guard = agc_core::DirectGuard::default();
    let direct_req = agc_core::DirectRequest {
        from_agent: from_agent.clone(),
        to_agent: resolved_id.clone(),
        query: query.to_string(),
        context: context.map(str::to_string),
        room_id: opts.thread.map(|t| t.to_string()),
        depth: opts.depth,
        call_chain: opts.call_chain.clone(),
    };
    let (_next_depth, _next_chain) = guard.check(&direct_req, &resolved_id)?;

    let exchange_id = agc_core::new_id("dm");
    let record_exchange = |exchange: &codeany_core::bots::PeerExchange| {
        if let Some(source_thread) = opts.thread {
            let _ = codeany_core::device_cli::call(
                device,
                "bots.record_peer_exchange",
                json!({
                    "source_thread": source_thread,
                    "exchange": exchange,
                }),
            );
        }
    };

    // Prefer delivering directly into the target Bot's 1-on-1 chat so the exchange
    // is visible (with unread badge) on BOTH sides — just like DouChat.
    let (target_chat_id, wait_thread_id, turn_id) = if let Some(bot_id) = matched_bot_id.as_deref() {
        let resp = codeany_core::device_cli::call(
            device,
            "bots.peer_message",
            json!({
                "bot_id": bot_id,
                "from_name": from_agent,
                "query": query,
                "context": context,
            }),
        )?;
        let chat_id = resp["chat_id"].as_u64().ok_or_else(|| anyhow!("bots.peer_message missing chat_id"))?;
        let member_thread_id = resp["member_thread_id"]
            .as_u64()
            .ok_or_else(|| anyhow!("bots.peer_message missing member_thread_id"))?;
        let turn_id = resp["turn_id"]
            .as_str()
            .ok_or_else(|| anyhow!("bots.peer_message missing turn_id"))?
            .to_string();
        if let Some(name) = resp["to_name"].as_str() {
            resolved_name = name.to_string();
        }
        if let Some(avatar) = resp["to_avatar"].as_str() {
            matched_bot_avatar = Some(avatar.to_string());
        }
        (Some(chat_id), member_thread_id, turn_id)
    } else {
        let preview: String = query.lines().next().unwrap_or(query).chars().take(64).collect();
        let prompt = format!(
            "[Peer: {from_agent} -> {resolved_name}] {preview}\n\n{}",
            agc_core::build_direct_prompt(&from_agent, &resolved_name, query, context, None)
        );
        let start = Start {
            project,
            workspace: None,
            agent: agent_id,
            agent_device: None,
            model,
            effort: None,
            access: access.or_else(|| Some("edit".to_string())),
        };
        let (id, turn_id) = thread_cli::start_thread(device, &prompt, start)?;
        (None, id, turn_id)
    };

    let mut exchange = codeany_core::bots::PeerExchange {
        id: exchange_id,
        from_name: from_agent,
        to_bot_id: matched_bot_id,
        to_name: resolved_name.clone(),
        to_avatar: matched_bot_avatar,
        query: query.to_string(),
        reply: None,
        error: None,
        target_chat_id,
        at: codeany_core::threads::now_secs(),
    };
    record_exchange(&exchange);

    if !wait {
        return Ok(serde_json::to_string(&json!({
            "target": resolved_name,
            "chat_id": target_chat_id,
            "thread_id": wait_thread_id,
            "turn_id": turn_id,
        }))?);
    }

    match thread_cli::wait_for(device, wait_thread_id, &turn_id, Some(WAIT))? {
        Some(ended) => {
            if let Some(error) = ended.error {
                exchange.error = Some(error.clone());
                if !ended.reply.trim().is_empty() {
                    exchange.reply = Some(ended.reply.clone());
                }
                record_exchange(&exchange);
                Ok(format!("Peer {resolved_name} failed: {error}\n\n{}", ended.reply))
            } else {
                exchange.reply = Some(ended.reply.clone());
                record_exchange(&exchange);
                Ok(format!("Peer {resolved_name} replied (and posted to their private chat):\n\n{}", ended.reply))
            }
        }
        None => Ok(format!("Peer {resolved_name} is still working; check their private chat or read thread {wait_thread_id} later.")),
    }
}

fn fetch_bots_and_groups(device: Option<&str>) -> Result<(Vec<codeany_core::bots::Bot>, Vec<codeany_core::bots::Group>)> {
    let resp = codeany_core::device_cli::call(device, "bots.list", json!({}))?;
    let bots: Vec<codeany_core::bots::Bot> = serde_json::from_value(resp["bots"].clone()).unwrap_or_default();
    let groups: Vec<codeany_core::bots::Group> = serde_json::from_value(resp["groups"].clone()).unwrap_or_default();
    Ok((bots, groups))
}

fn find_bot_ref<'a>(bots: &'a [codeany_core::bots::Bot], query: &str) -> Option<&'a codeany_core::bots::Bot> {
    let q = query.trim().trim_start_matches('@');
    bots.iter()
        .find(|b| b.id == q || b.name.eq_ignore_ascii_case(q))
}

fn resolve_target_group(
    device: Option<&str>,
    groups: &[codeany_core::bots::Group],
    query: Option<&str>,
    source_thread: Option<u64>,
) -> Result<codeany_core::bots::Group> {
    if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
        return groups
            .iter()
            .find(|g| g.id == q || g.name.eq_ignore_ascii_case(q))
            .cloned()
            .ok_or_else(|| anyhow!("group not found: {q}"));
    }
    if let Some(tid) = source_thread {
        let resp = codeany_core::device_cli::call(device, "groups.current", json!({ "thread": tid }))?;
        if let Ok(group) = serde_json::from_value::<codeany_core::bots::Group>(resp["group"].clone()) {
            return Ok(group);
        }
    }
    Err(anyhow!("group is required when not running inside a group chat (use list_groups to see group names)"))
}

pub fn create_bot_tool(device: Option<&str>, args: &Value) -> Result<String> {
    let name = args["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("name is required"))?;
    let description = args["description"].as_str().unwrap_or("").trim().to_string();
    let instructions = args["instructions"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let agent = args["agent"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let model = args["model"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let access = args["access"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("edit")
        .to_string();
    let avatar = args["avatar"].as_str().unwrap_or("").trim().to_string();

    let profile = codeany_core::desktop_core::BotProfile {
        name: name.to_string(),
        avatar,
        description,
        instructions,
        agent,
        model,
        effort: None,
        access: Some(access.clone()),
    };
    let resp = codeany_core::device_cli::call(
        device,
        "bots.create",
        json!({
            "profile": profile,
            "preferred_agent": Value::Null,
            "access": access,
            "workspace": Value::Null,
        }),
    )?;
    Ok(serde_json::to_string_pretty(&resp)?)
}

pub fn update_bot_tool(device: Option<&str>, args: &Value) -> Result<String> {
    let query = args["bot"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("bot (name or id) is required"))?;
    let (bots, _) = fetch_bots_and_groups(device)?;
    let existing = find_bot_ref(&bots, query)
        .ok_or_else(|| anyhow!("bot not found: {query}"))?;
    if existing.is_cloud() {
        anyhow::bail!("Cloud agents are managed on FastClaw and cannot be edited locally.");
    }

    let profile = codeany_core::desktop_core::BotProfile {
        name: args["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| existing.name.clone()),
        avatar: args["avatar"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| existing.avatar.clone()),
        description: args["description"]
            .as_str()
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| existing.description.clone()),
        instructions: args["instructions"].as_str().map(|s| s.trim().to_string()),
        agent: args["agent"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        model: args["model"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        effort: None,
        access: args["access"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    };
    let resp = codeany_core::device_cli::call(
        device,
        "bots.edit_profile",
        json!({
            "id": existing.id,
            "profile": profile,
        }),
    )?;
    Ok(serde_json::to_string_pretty(&resp)?)
}

pub fn delete_bot_tool(device: Option<&str>, args: &Value) -> Result<String> {
    let query = args["bot"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("bot (name or id) is required"))?;
    let (bots, _) = fetch_bots_and_groups(device)?;
    let existing = find_bot_ref(&bots, query)
        .ok_or_else(|| anyhow!("bot not found: {query}"))?;
    let resp = codeany_core::device_cli::call(device, "bots.delete", json!({ "id": existing.id }))?;
    Ok(serde_json::to_string_pretty(&json!({
        "deleted": existing.name,
        "id": existing.id,
        "result": resp,
    }))?)
}

pub fn list_groups_tool(device: Option<&str>) -> Result<String> {
    let (bots, groups) = fetch_bots_and_groups(device)?;
    let views: Vec<Value> = groups
        .iter()
        .map(|g| {
            let members: Vec<Value> = g
                .bots
                .iter()
                .map(|bid| {
                    let name = bots.iter().find(|b| &b.id == bid).map(|b| b.name.as_str()).unwrap_or("(removed)");
                    json!({ "id": bid, "name": name })
                })
                .collect();
            let lead_name = g
                .lead_bot
                .as_deref()
                .and_then(|lid| bots.iter().find(|b| b.id == lid).map(|b| b.name.as_str()));
            json!({
                "id": g.id,
                "name": g.name,
                "description": g.description,
                "rules": g.rules,
                "folder": g.folder,
                "lead_bot": g.lead_bot,
                "lead_name": lead_name,
                "members": members,
            })
        })
        .collect();
    Ok(serde_json::to_string_pretty(&json!({ "groups": views }))?)
}

pub fn create_group_tool(device: Option<&str>, args: &Value) -> Result<String> {
    let name = args["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("name is required"))?;
    let raw_bots = args["bots"]
        .as_array()
        .ok_or_else(|| anyhow!("bots array (2–6 bot names or ids) is required"))?;
    let (bots, _) = fetch_bots_and_groups(device)?;

    let mut bot_ids: Vec<String> = Vec::new();
    for item in raw_bots {
        let q = item.as_str().ok_or_else(|| anyhow!("each entry in bots must be a string"))?;
        let matched = find_bot_ref(&bots, q).ok_or_else(|| anyhow!("bot not found: {q}"))?;
        if !bot_ids.contains(&matched.id) {
            bot_ids.push(matched.id.clone());
        }
    }
    if !(codeany_core::bots::GROUP_MIN..=codeany_core::bots::GROUP_MAX).contains(&bot_ids.len()) {
        return Err(anyhow!(
            "a group needs {}–{} unique bots (got {})",
            codeany_core::bots::GROUP_MIN,
            codeany_core::bots::GROUP_MAX,
            bot_ids.len()
        ));
    }

    let folder = args["folder"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let mut group = codeany_core::bots::Group::new(name.to_string(), bot_ids, folder);
    if let Some(desc) = args["description"].as_str() {
        group.description = desc.trim().to_string();
    }
    if let Some(rules) = args["rules"].as_str() {
        group.rules = rules.trim().to_string();
    }
    if let Some(lead_q) = args["lead"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        let lead_bot = find_bot_ref(&bots, lead_q).ok_or_else(|| anyhow!("lead bot not found: {lead_q}"))?;
        if !group.bots.contains(&lead_bot.id) {
            return Err(anyhow!("lead bot '{}' must be a member of the group", lead_bot.name));
        }
        group.lead_bot = Some(lead_bot.id.clone());
    }

    let resp = codeany_core::device_cli::call(
        device,
        "groups.save",
        json!({ "group": group, "workspace": Value::Null }),
    )?;
    Ok(serde_json::to_string_pretty(&resp)?)
}

pub fn mutate_group_member_tool(
    device: Option<&str>,
    args: &Value,
    source_thread: Option<u64>,
    add: bool,
) -> Result<String> {
    let bot_q = args["bot"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("bot (name or id) is required"))?;
    let group_q = args["group"].as_str();
    let (bots, groups) = fetch_bots_and_groups(device)?;
    let target_bot = find_bot_ref(&bots, bot_q).ok_or_else(|| anyhow!("bot not found: {bot_q}"))?;
    let mut group = resolve_target_group(device, &groups, group_q, source_thread)?;

    if add {
        if !group.bots.contains(&target_bot.id) {
            if group.bots.len() >= codeany_core::bots::GROUP_MAX {
                return Err(anyhow!(
                    "group '{}' already has the maximum of {} bots",
                    group.name,
                    codeany_core::bots::GROUP_MAX
                ));
            }
            group.bots.push(target_bot.id.clone());
        }
    } else {
        if !group.bots.contains(&target_bot.id) {
            return Err(anyhow!("bot '{}' is not in group '{}'", target_bot.name, group.name));
        }
        if group.bots.len() <= codeany_core::bots::GROUP_MIN {
            return Err(anyhow!(
                "group '{}' must keep at least {} bots",
                group.name,
                codeany_core::bots::GROUP_MIN
            ));
        }
        group.bots.retain(|id| id != &target_bot.id);
        if group.lead_bot.as_deref() == Some(target_bot.id.as_str()) {
            group.lead_bot = group.bots.first().cloned();
        }
    }

    let resp = codeany_core::device_cli::call(
        device,
        "groups.save",
        json!({ "group": group, "workspace": Value::Null }),
    )?;
    Ok(serde_json::to_string_pretty(&json!({
        "action": if add { "added" } else { "removed" },
        "bot": target_bot.name,
        "group": resp["group"]["name"],
        "chat_id": resp["id"],
        "members": resp["group"]["bots"],
    }))?)
}

pub fn update_group_tool(
    device: Option<&str>,
    args: &Value,
    source_thread: Option<u64>,
) -> Result<String> {
    let group_q = args["group"].as_str();
    let (bots, groups) = fetch_bots_and_groups(device)?;
    let mut group = resolve_target_group(device, &groups, group_q, source_thread)?;

    if let Some(name) = args["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        group.name = name.to_string();
    }
    if let Some(desc) = args["description"].as_str() {
        group.description = desc.trim().to_string();
    }
    if let Some(rules) = args["rules"].as_str() {
        group.rules = rules.trim().to_string();
    }
    if let Some(raw_folder) = args.get("folder") {
        if raw_folder.is_null() {
            group.folder = None;
        } else if let Some(s) = raw_folder.as_str() {
            let trimmed = s.trim();
            group.folder = (!trimmed.is_empty()).then(|| PathBuf::from(trimmed));
        }
    }
    if let Some(lead_q) = args["lead"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        let lead_bot = find_bot_ref(&bots, lead_q).ok_or_else(|| anyhow!("lead bot not found: {lead_q}"))?;
        if !group.bots.contains(&lead_bot.id) {
            return Err(anyhow!("lead bot '{}' is not a member of group '{}'", lead_bot.name, group.name));
        }
        group.lead_bot = Some(lead_bot.id.clone());
    }

    let resp = codeany_core::device_cli::call(
        device,
        "groups.save",
        json!({ "group": group, "workspace": Value::Null }),
    )?;
    Ok(serde_json::to_string_pretty(&resp)?)
}

pub fn show_bot_tool(device: Option<&str>, bot_query: &str) -> Result<String> {
    let (bots, _) = fetch_bots_and_groups(device)?;
    let bot = find_bot_ref(&bots, bot_query)
        .ok_or_else(|| anyhow!("bot `{bot_query}` not found"))?;
    Ok(serde_json::to_string_pretty(bot)?)
}

pub fn say_bot_tool(device: Option<&str>, bot_query: &str, message: &str) -> Result<String> {
    let (bots, _) = fetch_bots_and_groups(device)?;
    let bot = find_bot_ref(&bots, bot_query)
        .ok_or_else(|| anyhow!("bot `{bot_query}` not found"))?;
    let chat = codeany_core::device_cli::call(device, "bots.chat", json!({ "id": bot.id }))?;
    let thread_id = chat["thread"]["id"]
        .as_u64()
        .or_else(|| chat["thread_id"].as_u64())
        .or_else(|| chat["id"].as_u64())
        .ok_or_else(|| anyhow!("failed to open chat for bot `{}`", bot.name))?;
    let msg: codeany_core::threads::UserMessage = message.into();
    let resp = codeany_core::device_cli::call(
        device,
        "bots.send",
        json!({ "id": thread_id, "message": msg }),
    )?;
    Ok(serde_json::to_string_pretty(&json!({
        "sent": true,
        "bot": bot.name,
        "thread_id": thread_id,
        "turns": resp["turns"],
    }))?)
}

pub fn bot_memory_get_tool(device: Option<&str>, bot_query: &str) -> Result<String> {
    let (bots, _) = fetch_bots_and_groups(device)?;
    let bot = find_bot_ref(&bots, bot_query)
        .ok_or_else(|| anyhow!("bot `{bot_query}` not found"))?;
    let resp = codeany_core::device_cli::call(device, "bots.memory_get", json!({ "id": bot.id }))?;
    Ok(serde_json::to_string_pretty(&resp)?)
}

pub fn bot_memory_set_tool(device: Option<&str>, bot_query: &str, content: &str) -> Result<String> {
    let (bots, _) = fetch_bots_and_groups(device)?;
    let bot = find_bot_ref(&bots, bot_query)
        .ok_or_else(|| anyhow!("bot `{bot_query}` not found"))?;
    let resp = codeany_core::device_cli::call(
        device,
        "bots.memory_set",
        json!({ "id": bot.id, "content": content }),
    )?;
    Ok(serde_json::to_string_pretty(&resp)?)
}

fn resolve_group_thread_id(device: Option<&str>, group_id: &str) -> Result<u64> {
    let reply = codeany_core::device_cli::call(device, "threads.changes", json!({ "epoch": "", "cursor": 0 }))?;
    for u in reply["updates"].as_array().into_iter().flatten() {
        let meta_group = u["meta"]["group"]["group"]
            .as_str()
            .or_else(|| u["meta"]["group"].as_str());
        if meta_group == Some(group_id) {
            if let Some(id) = u["meta"]["id"].as_u64() {
                return Ok(id);
            }
        }
    }
    Err(anyhow!("no active chat thread found for group `{group_id}`"))
}

pub fn show_group_tool(device: Option<&str>, group_query: Option<&str>, thread_id: Option<u64>) -> Result<String> {
    let (_, groups) = fetch_bots_and_groups(device)?;
    let group = resolve_target_group(device, &groups, group_query, thread_id)?;
    let chat_thread = resolve_group_thread_id(device, &group.id).ok();
    let mut val = serde_json::to_value(&group)?;
    if let Some(tid) = chat_thread {
        val["thread_id"] = json!(tid);
    }
    Ok(serde_json::to_string_pretty(&val)?)
}

pub fn say_group_tool(
    device: Option<&str>,
    group_query: Option<&str>,
    thread_id: Option<u64>,
    message: &str,
) -> Result<String> {
    let (_, groups) = fetch_bots_and_groups(device)?;
    let group = resolve_target_group(device, &groups, group_query, thread_id)?;
    let group_thread = resolve_group_thread_id(device, &group.id)?;
    let msg: codeany_core::threads::UserMessage = message.into();
    let resp = codeany_core::device_cli::call(
        device,
        "bots.send",
        json!({ "id": group_thread, "message": msg }),
    )?;
    Ok(serde_json::to_string_pretty(&json!({
        "sent": true,
        "group": group.name,
        "thread_id": group_thread,
        "turns": resp["turns"],
    }))?)
}

pub fn stop_group_tool(
    device: Option<&str>,
    group_query: Option<&str>,
    thread_id: Option<u64>,
) -> Result<String> {
    let (_, groups) = fetch_bots_and_groups(device)?;
    let group = resolve_target_group(device, &groups, group_query, thread_id)?;
    let group_thread = resolve_group_thread_id(device, &group.id)?;
    codeany_core::device_cli::call(device, "bots.stop", json!({ "id": group_thread }))?;
    Ok(serde_json::to_string_pretty(&json!({
        "stopped": true,
        "group": group.name,
        "thread_id": group_thread,
    }))?)
}
