//! Bots in the agent panel: the Bots section of the sidebar, the dialogs
//! that make bots and group chats, and the bot/group chat view.

use std::{ops::Range, path::{Path, PathBuf}};

use gpui_kit::assets::IconName;
use gpui_kit::base::input::{Enter, Escape, MoveDown, MoveUp};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu},
    shimmer::ShimmerText,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::AgentPanel;
use crate::bot_dialog::{BotDialog, BotDialogEvent, GroupDialog, GroupDialogEvent};
use crate::bots::{self, Bot, GroupMessage};
use crate::i18n::{t, tf};
use crate::style::AppButtonStyle as _;
use crate::style::layout;
use crate::style::size::{ICON, TEXT};
use crate::threads::{ChatItem, Thread, ToolStatus, UserMessage, clock_time, display_title};

/// One virtualized row in a bot or group chat transcript.
pub(super) enum GroupChatRow {
    Intro,
    Message {
        ix: usize,
        next_reply_ix: Option<usize>,
        divider: Option<String>,
        gap_px: f32,
        show_sender: bool,
    },
    Working {
        bot_id: String,
    },
    BottomSpacer,
}

/// A row of the Bots section: a bot (and its conversations, the latest
/// first) or a group chat.
enum BotEntry {
    /// A bot, its chat (made when first opened), its latest preview line, and
    /// when that was last updated: one chat per bot.
    Bot(Bot, Option<u64>, Option<String>, u64),
    Group(u64, String, Vec<Bot>, Option<String>, u64),
}

impl AgentPanel {
    // ---- Actions ------------------------------------------------------------

    /// Offered agents and favorites for a bot dialog on `machine`.
    fn bot_dialog_agents(
        &self,
        machine: Option<&str>,
        keep_agent: Option<&str>,
    ) -> (Option<Result<Vec<agl::protocol::AgentInfo>, String>>, Vec<(String, String)>) {
        let s = self.s();
        let enabled = s.store.enabled_agents_for(machine);
        let key = machine.map(str::to_owned);
        let agents = s.agents_cache.get(&key).map(|result| {
            result.as_ref().map(|list| {
                list.iter()
                    .filter(|a| a.available && (enabled.contains(&a.id) || keep_agent == Some(a.id.as_str())))
                    .cloned()
                    .collect()
            }).map_err(Clone::clone)
        });
        let favorites = s
            .store
            .favorites
            .iter()
            .filter(|(a, _)| enabled.contains(a))
            .cloned()
            .collect();
        (agents, favorites)
    }

    pub(crate) fn refresh_bot_dialog_agents(&mut self, machine: Option<Option<&str>>, cx: &mut Context<Self>) {
        let Some(dialog) = self.bot_dialog.as_ref().map(|(d, _)| d.clone()) else {
            return;
        };
        let (dialog_machine, keep_agent) = {
            let d = dialog.read(cx);
            let m = d.machine().map(str::to_owned);
            let keep = (!d.selected_agent().is_empty()).then(|| d.selected_agent().to_owned());
            (m, keep)
        };
        if let Some(target) = machine
            && dialog_machine.as_deref() != target
        {
            return;
        }
        let (agents, favorites) = self.bot_dialog_agents(dialog_machine.as_deref(), keep_agent.as_deref());
        dialog.update(cx, |dialog, cx| dialog.set_agents(agents, favorites, cx));
    }

    /// Make a bot, or edit bot `id`.
    pub(crate) fn open_bot_dialog(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let (bot, machine) = match &id {
            Some(id) => {
                let s = self.s();
                let Some(mut bot) = s.store.bot(id).cloned() else { return };
                // Cloud-backed bots (e.g. FastClaw) are managed remotely and cannot be edited locally.
                if bot.is_cloud() {
                    return;
                }
                // Prefer the live private chat's agent/model/effort if present.
                if let Some(chat) = s.store.threads.iter().find(|t| {
                    t.machine == bot.device && t.is_bot_chat() && t.bot.as_deref() == Some(bot.id.as_str())
                }) && !chat.agent.is_empty()
                {
                    bot.agent = chat.agent.clone();
                    bot.model = chat.model.clone();
                    bot.effort = chat.effort.clone();
                }
                let machine = bot.device.clone();
                (Some(bot), machine)
            }
            None => {
                let machine = self
                    .s()
                    .store
                    .workspaces
                    .iter()
                    .find(|w| Some(&w.id) == self.workspace.as_ref())
                    .and_then(|w| w.device.clone());
                (None, machine)
            }
        };
        let keep_agent = bot.as_ref().filter(|b| !b.agent.is_empty()).map(|b| b.agent.as_str());
        let (agents, favorites) = self.bot_dialog_agents(machine.as_deref(), keep_agent);
        if agents.is_none() {
            let target = machine.clone();
            self.hub.update(cx, |hub, cx| hub.detect_agents(target, cx));
        }
        let default = if machine == self.agents_machine {
            (self.agent.clone(), self.model.clone(), self.effort.clone())
        } else {
            let s = self.s();
            (s.store.agent.clone(), s.store.model.clone(), s.store.effort.clone())
        };
        let editing = id.is_some();
        let dialog = cx.new(|cx| BotDialog::new(bot, machine, agents, favorites, default, window, cx));
        let subscription = cx.subscribe_in(&dialog, window, move |this: &mut Self, _, event, window, cx| {
            this.on_bot_dialog(id.as_deref(), event, window, cx)
        });
        self.bot_dialog = Some((dialog.clone(), subscription));
        let content = dialog.clone();
        window.open_dialog(cx, move |popup, _, _| {
            popup
                .w(px(crate::bot_dialog::BOT_WIDTH))
                .centered()
                .title(t(if editing { "Edit bot" } else { "Create new Bot" }))
                .on_ok(|_, _, _| false)
                .child(content.clone())
        });
        window.defer(cx, move |window, cx| dialog.update(cx, |dialog, cx| dialog.focus(window, cx)));
    }

    fn on_bot_dialog(&mut self, id: Option<&str>, event: &BotDialogEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mut created = None;
        match event {
            BotDialogEvent::Save(profile) => {
                if let Some(id) = id {
                    if !self.hub.update(cx, |hub, cx| hub.edit_bot_profile(id, profile.clone(), cx)) {
                        return;
                    }
                    if let Some(agent) = profile.agent.as_deref().filter(|a| !a.is_empty()) {
                        self.picker.update(cx, |picker, cx| picker.ensure_models(agent, cx));
                    }
                } else {
                    let Some(id) = self.hub.update(cx, |hub, cx| {
                        hub.create_bot(
                            profile.clone(),
                            profile.agent.clone().or_else(|| self.agent.clone()),
                            "full".to_string(),
                            self.workspace.clone(),
                            cx,
                        )
                    }) else {
                        return;
                    };
                    created = Some(id);
                }
                self.set_sidebar_tab(super::SidebarTab::Bots, cx);
            }
            BotDialogEvent::ToggleFavorite { agent, model } => {
                let key = (agent.clone(), model.clone());
                let favorites = {
                    let mut s = self.sm();
                    if let Some(ix) = s.store.favorites.iter().position(|f| *f == key) {
                        s.store.favorites.remove(ix);
                    } else {
                        s.store.favorites.push(key);
                    }
                    s.store.favorites.clone()
                };
                self.picker.update(cx, |picker, cx| picker.set_favorites(favorites.clone(), cx));
                if let Some((dialog, _)) = &self.bot_dialog {
                    dialog.update(cx, |dialog, cx| dialog.set_favorites(favorites, cx));
                }
                self.s().store.save();
                cx.notify();
                return;
            }
            BotDialogEvent::OpenAgentSettings(machine) => {
                window.close_dialog(cx);
                self.bot_dialog = None;
                cx.emit(super::AgentPanelEvent::OpenAgentSettings(machine.clone()));
                cx.notify();
                return;
            }
            BotDialogEvent::SignIn { machine, command } => {
                window.close_dialog(cx);
                self.bot_dialog = None;
                cx.emit(super::AgentPanelEvent::RunInTerminal {
                    machine: machine.clone(),
                    command: command.clone(),
                });
                cx.notify();
                return;
            }
            BotDialogEvent::Cancel => {}
        }
        window.close_dialog(cx);
        self.bot_dialog = None;
        if let Some(id) = created {
            self.open_bot(&id, window, cx);
        }
        cx.notify();
    }

    /// Start a group chat, or edit group chat `id`.
    pub(crate) fn open_group_dialog(&mut self, id: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        let (group, machine) = match id {
            Some(id) => {
                let s = self.s();
                let Some(thread) = s.thread(id) else { return };
                let Some(group) = s.store.group_of(thread) else { return };
                let machine = group.device.clone().or_else(|| thread.machine.clone());
                (Some(group.clone()), machine)
            }
            None => {
                let machine = self
                    .s()
                    .store
                    .workspaces
                    .iter()
                    .find(|w| Some(&w.id) == self.workspace.as_ref())
                    .and_then(|w| w.device.clone());
                (None, machine)
            }
        };
        let all = self.workspace_bots();
        let projects = self.device_projects();
        let editing = group.is_some();
        let dialog = cx.new(|cx| GroupDialog::new(all, group, machine, projects, window, cx));
        let subscription = cx.subscribe_in(&dialog, window, move |this: &mut Self, _, event: &GroupDialogEvent, window, cx| {
            this.on_group_dialog(id, event, window, cx)
        });
        self.group_dialog = Some((dialog.clone(), subscription));
        let content = dialog.clone();
        window.open_dialog(cx, move |popup, _, _| {
            popup
                .w(px(crate::bot_dialog::WIDTH))
                .centered()
                .title(t(if editing { "Edit group chat" } else { "New group chat" }))
                .on_ok(|_, _, _| false)
                .child(content.clone())
        });
        window.defer(cx, move |window, cx| dialog.update(cx, |dialog, cx| dialog.focus(window, cx)));
    }

    fn on_group_dialog(&mut self, id: Option<u64>, event: &GroupDialogEvent, window: &mut Window, cx: &mut Context<Self>) {
        let chat = if let GroupDialogEvent::Save(group) = event {
            let (group, workspace) = (group.clone(), self.workspace.clone());
            let Some(chat) = self.hub.update(cx, |hub, cx| hub.save_group(group, workspace, cx)) else {
                return;
            };
            Some(chat)
        } else {
            None
        };
        window.close_dialog(cx);
        self.group_dialog = None;
        if let Some(chat) = chat.filter(|_| id.is_none()) {
            self.set_sidebar_tab(super::SidebarTab::Bots, cx);
            self.select_thread(chat, window, cx);
        } else if matches!(event, GroupDialogEvent::NewBot) {
            self.open_bot_dialog(None, window, cx);
        }
        cx.notify();
    }

    /// Show the private chat with `bot`.
    pub(crate) fn open_bot(&mut self, bot: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.hub.update(cx, |hub, cx| hub.bot_chat(bot, cx)) {
            self.select_thread(id, window, cx);
        }
    }

    pub(crate) fn open_im_channels_for_bot(
        &mut self,
        bot_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(bot) = self.s().store.bot(&bot_id).cloned() else { return };
        let title = tf("IM Channels · {name}", &[("name", bot.name.clone())]);
        let dialog = cx.new(|cx| {
            crate::im_channel_dialog::ImChannelDialog::new(
                "bot".into(),
                bot.id.clone(),
                bot.name.clone(),
                bot.device.clone(),
                cx,
            )
        });
        window.open_dialog(cx, move |popup, _, _| {
            popup
                .w(px(crate::im_channel_dialog::WIDTH))
                .centered()
                .title(title.clone())
                .on_ok(|_, _, _| false)
                .child(dialog.clone())
        });
    }

    pub(crate) fn open_im_channels_for_group(
        &mut self,
        thread_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let info = {
            let s = self.s();
            s.thread(thread_id).and_then(|t| {
                let gid = t.group.as_ref()?.group.clone()?;
                let name = s
                    .store
                    .group(&gid)
                    .map(|g| g.name.clone())
                    .unwrap_or_else(|| t.title.clone());
                Some((gid, name, t.machine.clone()))
            })
        };
        let Some((gid, name, device)) = info else { return };
        let title = tf("IM Channels · {name}", &[("name", name.clone())]);
        let dialog = cx.new(|cx| {
            crate::im_channel_dialog::ImChannelDialog::new("group".into(), gid, name, device, cx)
        });
        window.open_dialog(cx, move |popup, _, _| {
            popup
                .w(px(crate::im_channel_dialog::WIDTH))
                .centered()
                .title(title.clone())
                .on_ok(|_, _, _| false)
                .child(dialog.clone())
        });
    }

    /// Bots imported from FastClaw on `device` (`None` = this device).
    pub(crate) fn imported_fastclaw_bots(&self, device: Option<&str>) -> Vec<Bot> {
        self.s()
            .store
            .bots
            .iter()
            .filter(|b| b.device.as_deref() == device && b.is_fastclaw())
            .cloned()
            .collect()
    }

    /// Local or remote Bots and Groups on `device` (`None` = this device) that
    /// an IM channel can bind to: `(kind, id, display_name)`.
    pub(crate) fn im_targets_on_device(&self, device: Option<&str>) -> Vec<(String, String, String)> {
        let s = self.s();
        let mut out: Vec<(String, String, String)> = s
            .store
            .bots
            .iter()
            .filter(|b| b.device.as_deref() == device)
            .map(|b| ("bot".to_string(), b.id.clone(), b.name.clone()))
            .collect();
        out.extend(
            s.store
                .groups
                .iter()
                .filter(|g| g.device.as_deref() == device)
                .map(|g| ("group".to_string(), g.id.clone(), g.name.clone())),
        );
        out
    }

    /// Import or refresh FastClaw cloud agents as read-only bots on `device`.
    pub(crate) fn import_fastclaw_bots(
        &mut self,
        base_url: String,
        agents: Vec<crate::fastclaw::RemoteAgent>,
        device: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<Vec<Bot>, String> {
        let workspace = self
            .workspace
            .clone()
            .filter(|ws_id| {
                self.s()
                    .store
                    .workspaces
                    .iter()
                    .any(|w| &w.id == ws_id && w.device == device)
            });
        self.hub.update(cx, |hub, cx| {
            hub.import_cloud_bots(base_url, agents, workspace, device, cx)
        })
    }

    /// Enter Bot mode and open the private chat for cloud bot `bot_id`.
    /// Returns `Ok(())` when the chat opened, or `Err(msg)` if opening failed.
    pub(crate) fn open_cloud_bot(&mut self, bot_id: &str, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        let id = self.hub.update(cx, |hub, cx| hub.bot_chat_result(bot_id, cx))?;
        self.select_thread(id, window, cx);
        Ok(())
    }

    /// Whether bot `id` is backed by a cloud agent (read-only locally).
    pub(crate) fn is_cloud_bot(&self, id: &str) -> bool {
        self.s().store.bot(id).is_some_and(Bot::is_cloud)
    }

    /// Bots backed by Grok Bot on `device` (`None` = this device).
    pub(crate) fn imported_grok_bots(&self, device: Option<&str>) -> Vec<Bot> {
        self.s()
            .store
            .bots
            .iter()
            .filter(|b| b.device.as_deref() == device && b.is_grok_bot())
            .cloned()
            .collect()
    }

    /// Sync (create or update) the read-only Bot for a Grok Bot entry on `device`.
    pub(crate) fn sync_grok_bot(
        &mut self,
        entry: crate::grok_bot::PublicBotEntry,
        device: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<Bot, String> {
        let workspace = self.workspace.clone().filter(|ws_id| {
            self.s()
                .store
                .workspaces
                .iter()
                .any(|w| &w.id == ws_id && w.device == device)
        });
        self.hub
            .update(cx, |hub, cx| hub.sync_grok_bot(entry, workspace, device, cx))
    }

    /// Remove the read-only Bot for a Grok Bot entry on `device`.
    pub(crate) fn delete_grok_bot(&mut self, entry_id: String, device: Option<String>, cx: &mut Context<Self>) {
        self.hub
            .update(cx, |hub, cx| hub.delete_grok_bot(entry_id, device, cx));
    }

    fn confirm_delete_bot(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.s().store.bot(&id).map(|b| b.name.clone()) else { return };
        let answer = window.prompt(
            PromptLevel::Warning,
            &tf("Delete the bot “{name}”?", &[("name", name)]),
            Some(t("This also deletes its conversations.")),
            &[PromptButton::ok(t("Delete")), PromptButton::cancel(t("Cancel"))],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                this.update(cx, |this, cx| this.hub.update(cx, |hub, cx| hub.delete_bot(&id, cx))).ok();
            }
        })
        .detach();
    }

    /// Send what is in the composer to group chat `id`.
    pub(crate) fn send_to_group(&mut self, id: u64, message: UserMessage, cx: &mut Context<Self>) -> bool {
        let sent = self.hub.update(cx, |hub, cx| hub.send_to_group(id, message, cx));
        if sent {
            self.group_follow = true;
            self.group_list.set_follow_mode(FollowMode::Tail);
        }
        sent
    }

    // ---- Sidebar ------------------------------------------------------------

    /// The bots of the workspace shown.
    pub(super) fn workspace_bots(&self) -> Vec<Bot> {
        let s = self.s();
        s.store
            .bots
            .iter()
            .filter(|b| self.workspace.is_some() && s.store.bot_workspace(b).map(|w| &w.id) == self.workspace.as_ref())
            .cloned()
            .collect()
    }

    /// Bots offered in the new-conversation target picker, in the same
    /// most-recently-active order as the sidebar.
    pub(super) fn picker_bots(&self) -> Vec<crate::project_picker::BotOption> {
        if !self.workspace_has_bots() {
            return Vec::new();
        }
        self.bot_entries()
            .into_iter()
            .filter_map(|entry| match entry {
                BotEntry::Bot(bot, _, _, _) => Some(crate::project_picker::BotOption {
                    id: bot.id,
                    name: bot.name,
                    avatar: bot.avatar,
                }),
                BotEntry::Group(..) => None,
            })
            .collect()
    }

    /// Whether the workspace shown supports bots and Bots are enabled in Settings.
    pub(crate) fn workspace_has_bots(&self) -> bool {
        let s = self.s();
        if !s.store.sidebar_tabs.bots {
            return false;
        }
        let Some(ws) = s.store.workspaces.iter().find(|w| Some(&w.id) == self.workspace.as_ref()) else {
            return false;
        };
        match ws.device.as_deref() {
            None => true,
            Some(machine) => {
                !ws.id.starts_with(crate::threads::LEGACY_WORKSPACE)
                    && (!crate::ssh::is_ssh(machine) || crate::ssh::keeps_own(machine))
                    && crate::desktop_core::client::supports_bots(machine)
            }
        }
    }

    /// `(running, unread)` state for the Bots tab badge in the active workspace.
    pub(crate) fn bots_tab_badge(&self) -> (bool, bool) {
        if !self.workspace_has_bots() {
            return (false, false);
        }
        let bots = self.workspace_bots();
        let s = self.s();
        let mut running = false;
        let mut unread = false;
        for bot in &bots {
            if let Some(chat) = s.store.threads.iter().find(|t| {
                t.machine == bot.device
                    && t.is_bot_chat()
                    && t.group.is_some()
                    && t.bot.as_deref() == Some(&bot.id)
            }) {
                running |= !s.group_busy(chat.id).is_empty();
                unread |= s.unread.contains(&chat.id);
            }
        }
        if cfg!(feature = "bot-groups") {
            for thread in s.store.threads.iter().filter(|t| t.is_group_chat() && !t.settled && self.in_active_workspace(t)) {
                running |= !s.group_busy(thread.id).is_empty();
                unread |= s.unread.contains(&thread.id);
            }
        }
        (running, unread)
    }

    fn bot_entries(&self) -> Vec<BotEntry> {
        let bots = self.workspace_bots();
        let s = self.s();
        let mut entries = Vec::new();
        for bot in &bots {
            let chat = s.store.threads.iter().find(|t| {
                t.machine == bot.device
                    && t.is_bot_chat()
                    && t.group.is_some()
                    && t.bot.as_deref() == Some(&bot.id)
            });
            let preview = chat
                .and_then(|t| t.group.as_ref())
                .and_then(|g| last_chat_preview(g, &[], false))
                .or_else(|| {
                    let desc = markdown_preview_text(&bot.description);
                    (!desc.is_empty()).then_some(desc)
                });
            let updated = chat.map_or(bot.created_at, |t| t.updated_at.max(bot.created_at));
            entries.push(BotEntry::Bot(bot.clone(), chat.map(|t| t.id), preview, updated));
        }
        if cfg!(feature = "bot-groups") {
            for thread in s.store.threads.iter().filter(|t| t.is_group_chat() && !t.settled && self.in_active_workspace(t)) {
                let group = thread.group.as_ref().expect("a group");
                let members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
                let preview = last_chat_preview(group, &members, true);
                entries.push(BotEntry::Group(thread.id, thread.title.clone(), members, preview, thread.updated_at));
            }
        }
        // Like a messenger: the latest conversation first.
        entries.sort_by_key(|e| {
            let (updated, key) = match e {
                BotEntry::Bot(bot, _, _, updated) => (*updated, bot.id.clone()),
                BotEntry::Group(id, _, _, _, updated) => (*updated, id.to_string()),
            };
            (std::cmp::Reverse(updated), key)
        });
        entries
    }

    /// Bots and group chats in the active workspace, formatted for the search palette.
    pub(crate) fn search_bot_items(&self) -> Vec<crate::search_palette::Item> {
        self.bot_entries()
            .into_iter()
            .map(|entry| match entry {
                BotEntry::Bot(bot, _, preview, updated) => {
                    let detail = {
                        let desc = markdown_preview_text(&bot.description);
                        if !desc.is_empty() {
                            Some(desc)
                        } else {
                            preview
                        }
                    };
                    crate::search_palette::bot_item(&bot, detail, updated)
                }
                BotEntry::Group(thread_id, title, members, preview, updated) => {
                    let names: Vec<&str> = members.iter().map(|b| b.name.as_str()).collect();
                    let detail = if !names.is_empty() {
                        Some(names.join(t(", ")))
                    } else {
                        preview
                    };
                    crate::search_palette::group_item(thread_id, title, detail, updated)
                }
            })
            .collect()
    }

    /// The Bots section of the sidebar (standalone tab or collapsible section in unified List layout).
    pub(crate) fn render_bots_section(
        &self,
        list: Stateful<Div>,
        collapsible: bool,
        collapsed: bool,
        top_gap: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        if !self.workspace_has_bots() {
            return list;
        }
        let theme = cx.theme().clone();
        let icon_button = |id: &'static str, icon: IconName| {
            crate::style::chrome_button(id).child(Icon::new(icon).size(ICON)).text_color(theme.muted_foreground)
        };
        let header = div()
            .id("bots-section-row")
            .flex_none()
            .when(top_gap, |d| d.mt(layout::SPACE_3))
            .h(layout::SIDEBAR_NAV_ROW)
            .flex()
            .items_center()
            .px(layout::SIDEBAR_ROW_INSET)
            .child(
                div()
                    .id("bots-section")
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_1)
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Bots"))
                    .when(collapsible, |d| {
                        d.cursor_pointer()
                            .hover(|d| d.text_color(theme.foreground))
                            .child(
                                Icon::new(if collapsed {
                                    IconName::ChevronRight
                                } else {
                                    IconName::ChevronDown
                                })
                                .size(px(12.)),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                if !this.collapsed_sections.insert(super::SidebarTab::Bots) {
                                    this.collapsed_sections.remove(&super::SidebarTab::Bots);
                                }
                                cx.notify();
                            }))
                    }),
            )
            .child(
                div()
                    .id("bots-section-actions")
                    .flex_none()
                    .flex()
                    .items_center()
                    .when(cfg!(feature = "bot-groups"), |actions| {
                        actions.child(
                            icon_button("new-group-chat", IconName::Users)
                                .accessibility_label(t("New group chat"))
                                .on_click(cx.listener(|this, _, window, cx| this.open_group_dialog(None, window, cx)))
                                .app_tooltip(t("New group chat")),
                        )
                    })
                    .child(
                        icon_button("new-bot", IconName::Plus)
                            .accessibility_label(t("Create bot"))
                            .on_click(cx.listener(|this, _, window, cx| this.open_bot_dialog(None, window, cx)))
                            .app_tooltip(t("Create bot")),
                    ),
            );
        let mut list = list.child(header);
        if collapsed {
            return list;
        }
        let entries = self.bot_entries();
        if entries.is_empty() {
            return list.child(
                div()
                    .id("bots-empty")
                    .px(layout::SIDEBAR_ROW_INSET)
                    .py_1()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("No bots yet")),
            );
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        for entry in entries {
            rows.push(self.render_bot_row(entry, cx));
        }
        list = list.child(div().flex_none().flex().flex_col().gap(px(2.)).children(rows));
        list
    }

    fn render_bot_row(&self, entry: BotEntry, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let panel = cx.entity().downgrade();
        let s = self.s();
        // A chat is marked while it, or a thread of its bots' work, is shown.
        let shown = (!self.is_terminal_tab_active())
            .then(|| self.active.and_then(|id| s.thread(id)).map(|t| t.member_of.unwrap_or(t.id)))
            .flatten();
        let (key, face, title, subtitle, active, busy, unread): (SharedString, AnyElement, String, Option<String>, bool, bool, bool) =
            match &entry {
                BotEntry::Bot(bot, chat, preview, _) => (
                    format!("bot-{}", bot.id).into(),
                    bots::avatar(&bot.avatar, &bot.id, px(36.), cx).into_any_element(),
                    bot.name.clone(),
                    preview.clone(),
                    chat.is_some() && shown == *chat,
                    chat.is_some_and(|c| !self.hub.read(cx).group_busy(c).is_empty()),
                    chat.is_some_and(|c| s.unread.contains(&c)),
                ),
                BotEntry::Group(id, title, members, preview, _) => (
                    format!("group-{id}").into(),
                    stacked_avatars(members.iter(), px(36.), cx),
                    title.clone(),
                    preview.clone(),
                    shown == Some(*id),
                    !self.hub.read(cx).group_busy(*id).is_empty(),
                    s.unread.contains(id),
                ),
            };
        drop(s);
        let is_cloud = matches!(&entry, BotEntry::Bot(bot, _, _, _) if bot.is_cloud());
        let menu: Box<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu> = match &entry {
            BotEntry::Bot(bot, _, _, _) => Box::new(bot_menu(panel.clone(), bot.id.clone(), bot.is_cloud())),
            BotEntry::Group(id, _, _, _, _) => Box::new(group_menu(panel.clone(), *id)),
        };
        let menu = std::rc::Rc::new(menu);
        let target = match &entry {
            BotEntry::Bot(bot, _, _, _) => Ok(bot.id.clone()),
            BotEntry::Group(id, _, _, _, _) => Err(*id),
        };
        let open = cx.listener(move |this: &mut Self, _: &ClickEvent, window, cx| match &target {
            Ok(bot) => this.open_bot(bot, window, cx),
            Err(id) => this.select_thread(*id, window, cx),
        });
        let menu_background = theme.sidebar.opacity(1.).blend(if active { theme.list_active } else { theme.list_hover });
        let trigger_menu = menu.clone();
        div()
            .id(key)
            .group("bot-row")
            .flex_none()
            .min_h(px(56.))
            .py(px(9.))
            .px(px(10.))
            .flex()
            .items_center()
            .gap(px(10.))
            .rounded(px(12.))
            .cursor_pointer()
            .when(active, |this| this.bg(theme.list_active))
            .when(!active, |this| this.hover(|this| this.bg(theme.list_hover)))
            .child(face)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap(px(2.))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(TEXT)
                                    .font_weight(if unread { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                                    .text_color(theme.foreground)
                                    .child(display_title(&title)),
                            )
                            .when(is_cloud, |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .px_1p5()
                                        .py(px(1.))
                                        .rounded_sm()
                                        .bg(theme.secondary)
                                        .text_size(rems(0.72))
                                        .text_color(theme.muted_foreground)
                                        .child(t("Cloud")),
                                )
                            }),
                    )
                    .when_some(subtitle, |this, preview| {
                        this.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(rems(0.86))
                                .text_color(theme.muted_foreground)
                                .child(preview),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .relative()
                    .min_w(px(24.))
                    .h(px(36.))
                    .flex()
                    .items_center()
                    .justify_end()
                    .child(
                        div()
                            .group_hover("bot-row", |this| this.invisible())
                            .map(|this| {
                                if busy {
                                    this.child(super::render_working(cx))
                                } else if unread {
                                    this.child(div().size(px(8.)).rounded_full().bg(theme.primary))
                                } else {
                                    this
                                }
                            }),
                    )
                    .child(
                        div()
                            .absolute()
                            .right_0()
                            .top_0()
                            .h_full()
                            .flex()
                            .items_center()
                            .invisible()
                            .group_hover("bot-row", |this| this.visible())
                            .child(
                                crate::style::chrome_button("bot-row-menu")
                                    .custom(
                                        gpui_kit::component::button::ButtonCustomVariant::new(cx)
                                            .color(menu_background)
                                            .hover(menu_background)
                                            .active(menu_background)
                                            .foreground(theme.muted_foreground)
                                            .shadow(false),
                                    )
                                    .child(Icon::new(IconName::Ellipsis).size(ICON))
                                    .text_color(theme.muted_foreground)
                                    .on_click(|_, _, cx| cx.stop_propagation())
                                    .dropdown_menu(move |menu, window, cx| trigger_menu(menu, window, cx)),
                            ),
                    ),
            )
            .on_click(open)
            .context_menu(move |m, window, cx| menu(m, window, cx))
            .into_any_element()
    }

    // ---- Conversation -------------------------------------------------------

    pub(crate) fn render_group_avatar(&self, id: u64, size: Pixels, cx: &App) -> AnyElement {
        let s = self.s();
        let members = s
            .thread(id)
            .and_then(|thread| thread.group.as_ref())
            .into_iter()
            .flat_map(|chat| &chat.bots)
            .filter_map(|id| s.store.bot(id));
        stacked_avatars(members, size, cx)
    }

    fn sync_group_rows(&mut self, id: u64, cx: &Context<Self>) {
        let Some((rows, sigs)) = self.group_chat_rows(id, cx) else { return };
        if self.group_thread != Some(id) {
            self.group_thread = Some(id);
            self.group_follow = true;
            self.group_list.reset(sigs.len());
            self.group_list.set_follow_mode(FollowMode::Tail);
        } else {
            let old = self.group_sigs.len();
            let shared = old.min(sigs.len());
            for ix in (0..shared).filter(|&ix| self.group_sigs[ix] != sigs[ix]) {
                self.group_list.remeasure_items(ix..ix + 1);
            }
            if old != sigs.len() {
                self.group_list.splice(shared..old, sigs.len() - shared);
            }
        }
        self.group_rows = rows;
        self.group_sigs = sigs;
    }

    fn group_chat_rows(&self, id: u64, cx: &Context<Self>) -> Option<(Vec<GroupChatRow>, Vec<u64>)> {
        use std::hash::{Hash as _, Hasher as _};

        let s = self.s();
        let thread = s.thread(id)?;
        let group = thread.group.as_ref()?;
        let is_group = thread.is_group_chat();
        let remote = thread.machine.is_some();
        let probe_rev = if remote { self.remote_probe_rev } else { 0 };
        let members: Vec<&Bot> = group.bots.iter().filter_map(|b| s.store.bot(b)).collect();
        let private_bot_avatar = (!is_group)
            .then(|| members.first().map(|b| b.avatar.as_str()))
            .flatten();
        let busy = self.hub.read(cx).group_busy(id);

        let mut rows = Vec::with_capacity(group.messages.len() + busy.len() + 2);
        let mut sigs = Vec::with_capacity(group.messages.len() + busy.len() + 2);

        if group.messages.is_empty() && is_group {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            0u8.hash(&mut h);
            thread.title.hash(&mut h);
            s.store.group_of(thread).map(|g| g.description.as_str()).hash(&mut h);
            for bot in &members {
                (&bot.id, &bot.name, &bot.avatar, &bot.description).hash(&mut h);
            }
            rows.push(GroupChatRow::Intro);
            sigs.push(h.finish());
        }

        let mut previous: Option<&GroupMessage> = None;
        let mut skip_next = false;
        for (ix, message) in group.messages.iter().enumerate() {
            if skip_next {
                skip_next = false;
                continue;
            }
            let is_new_topic = ix > 0 && group.topics.iter().skip(1).any(|topic| topic.from == ix);
            let is_task_run = message.from.is_none() && message.task.is_some();
            let divider = chat_divider_label(is_new_topic, is_task_run, message.at);
            if divider.is_some() {
                previous = None;
            }
            let follows = previous.is_some_and(|p| p.from == message.from && message.at.saturating_sub(p.at) < 300);
            let gap_px: f32 = if follows { 8. } else { 18. };

            let mut next_reply_ix = None;
            let show_sender;
            match &message.from {
                None if message.peer_from.is_some() => {
                    show_sender = false;
                    if group.messages.get(ix + 1).is_some_and(|next| {
                        next.from.is_some()
                            && next.direct_messages.is_empty()
                            && next.images.is_empty()
                    }) {
                        next_reply_ix = Some(ix + 1);
                        skip_next = true;
                    }
                }
                None if message.text.trim().is_empty() && message.images.is_empty() => continue,
                None => {
                    show_sender = false;
                }
                Some(_) => {
                    show_sender = is_group && !follows;
                }
            }

            let mut h = std::collections::hash_map::DefaultHasher::new();
            (1u8, ix, next_reply_ix, &divider, gap_px.to_bits(), show_sender).hash(&mut h);
            (
                &message.from,
                message.at,
                message.error,
                message.text.len(),
                message.images.len(),
                &message.task,
                message.im_source.as_ref().map(|src| (&src.channel, &src.sender_name)),
            )
                .hash(&mut h);

            match &message.from {
                None if message.peer_from.is_some() => {
                    if let Some(peer) = message.peer_from.as_ref() {
                        (&peer.name, &peer.avatar, &peer.bot_id).hash(&mut h);
                    }
                    self.collapsed_peer_cards
                        .contains(&format!("incoming-{id}-{ix}"))
                        .hash(&mut h);
                    if let Some(rep) = next_reply_ix.and_then(|r_ix| group.messages.get(r_ix)) {
                        (&rep.from, rep.error, rep.text.len()).hash(&mut h);
                    }
                }
                None => {
                    (self.copied == Some((id, ix))).hash(&mut h);
                    private_bot_avatar.hash(&mut h);
                    if remote && !message.images.is_empty() {
                        probe_rev.hash(&mut h);
                    }
                }
                Some(bot_id) => {
                    if let Some(bot) = members.iter().find(|b| &b.id == bot_id) {
                        (&bot.name, &bot.avatar, bot.cloud_provider()).hash(&mut h);
                    }
                    let copied_in_row = self.copied.filter(|&(cid, k)| {
                        cid == id
                            && ((k >= 100_000 + ix * 64 && k < 100_000 + (ix + 1) * 64)
                                || (k >= 200_000 + ix * 64 && k < 200_000 + (ix + 1) * 64))
                    });
                    copied_in_row.hash(&mut h);
                    if let Some((member_id, range)) = s.bot_reply_turn(id, message)
                        && let Some(member) = s.thread(member_id)
                        && let Some(slice) = member.items.get(range.clone())
                    {
                        (member_id, range.start, range.end, slice.len()).hash(&mut h);
                        if let Some(first_work) = slice.iter().position(|item| {
                            !matches!(item, ChatItem::User(_) | ChatItem::Assistant(_) | ChatItem::TurnEnd { .. })
                        }) {
                            let key = (member_id, range.start + first_work);
                            self.worked.contains(&key).hash(&mut h);
                            if self.worked.contains(&key) {
                                for offset in 0..slice.len() {
                                    let item_key = (member_id, range.start + offset);
                                    (self.expanded.contains(&item_key), self.groups.get(&item_key)).hash(&mut h);
                                }
                            }
                        }
                    }
                    message.direct_messages.len().hash(&mut h);
                    for ex in &message.direct_messages {
                        (
                            &ex.id,
                            &ex.to_name,
                            ex.reply.as_ref().map(String::len),
                            ex.error.as_ref().map(String::len),
                            self.collapsed_peer_cards.contains(&ex.id),
                        )
                            .hash(&mut h);
                    }
                    if remote {
                        probe_rev.hash(&mut h);
                    }
                }
            }

            rows.push(GroupChatRow::Message {
                ix,
                next_reply_ix,
                divider,
                gap_px,
                show_sender,
            });
            sigs.push(h.finish());
            previous = Some(message);
        }

        for bot in busy.iter().filter_map(|b| members.iter().find(|m| &m.id == b)) {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (2u8, &bot.id, &bot.name, &bot.avatar, is_group, probe_rev).hash(&mut h);
            if let Some((member_id, range)) = s.bot_active_turn(id, &bot.id) {
                if let Some(exchanges) = s.active_peer_exchanges.get(&member_id) {
                    exchanges.len().hash(&mut h);
                    for ex in exchanges {
                        (
                            &ex.id,
                            ex.reply.as_ref().map(String::len),
                            ex.error.as_ref().map(String::len),
                            self.collapsed_peer_cards.contains(&ex.id),
                        )
                            .hash(&mut h);
                    }
                }
                if let Some(slice) = s.thread(member_id).and_then(|m| m.items.get(range)) {
                    slice.len().hash(&mut h);
                    for item in slice {
                        (std::mem::discriminant(item), crate::threads::item_weight(item)).hash(&mut h);
                    }
                }
            }
            rows.push(GroupChatRow::Working {
                bot_id: bot.id.clone(),
            });
            sigs.push(h.finish());
        }

        rows.push(GroupChatRow::BottomSpacer);
        sigs.push(u64::MAX);
        Some((rows, sigs))
    }

    fn render_group_row(&self, chat_id: u64, row_ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let mut container = div()
            .w_full()
            .min_w_0()
            .when_some(crate::style::content_max(cx), |d, w| d.max_w(w))
            .mx_auto()
            .px(layout::SPACE_6)
            .flex()
            .flex_col();
        if row_ix == 0 {
            container = container.pt(layout::SPACE_6);
        }

        let Some(row) = self.group_rows.get(row_ix) else {
            return container.h(layout::SPACE_6).into_any_element();
        };

        match row {
            GroupChatRow::BottomSpacer => container.h(layout::SPACE_6).into_any_element(),
            GroupChatRow::Intro => {
                let Some((title, description, members)) = ({
                    let s = self.s();
                    s.thread(chat_id).and_then(|thread| {
                        let group = thread.group.as_ref()?;
                        let members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
                        let description = s.store.group_of(thread).map(|g| g.description.clone()).unwrap_or_default();
                        Some((thread.title.clone(), description, members))
                    })
                }) else {
                    return container.into_any_element();
                };
                container
                    .child(self.render_group_intro(&title, &description, &members, cx))
                    .into_any_element()
            }
            GroupChatRow::Message {
                ix,
                next_reply_ix,
                divider,
                gap_px,
                show_sender,
            } => {
                let (ix, next_reply_ix, gap_px, show_sender) = (*ix, *next_reply_ix, *gap_px, *show_sender);
                let Some((is_group, chat_machine, chat_workspace, members, message, next_reply)) = ({
                    let s = self.s();
                    s.thread(chat_id).and_then(|thread| {
                        let group = thread.group.as_ref()?;
                        let message = group.messages.get(ix)?.clone();
                        let next_reply = next_reply_ix.and_then(|r_ix| group.messages.get(r_ix).cloned());
                        let is_group = thread.is_group_chat();
                        let chat_machine = thread.machine.clone();
                        let chat_workspace = if chat_machine.is_none() {
                            thread.chat_workspace()
                        } else {
                            group
                                .folder
                                .clone()
                                .or_else(|| thread.project.clone())
                                .or_else(|| {
                                    let device = chat_machine.as_deref()?;
                                    let bot_id = thread.bot.as_deref()?;
                                    self.resolve_remote_bot_workspace(device, bot_id, cx)
                                })
                        };
                        let members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
                        Some((is_group, chat_machine, chat_workspace, members, message, next_reply))
                    })
                }) else {
                    return container.into_any_element();
                };

                if let Some(label) = divider {
                    container = container.child(
                        div()
                            .when(ix > 0, |this| this.mt(px(22.)))
                            .when(ix == 0, |this| this.mb(px(18.)))
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_3)
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(div().flex_1().h(px(1.)).bg(theme.border))
                            .child(label.clone())
                            .child(div().flex_1().h(px(1.)).bg(theme.border)),
                    );
                }

                let private_bot = (!is_group).then(|| members.first()).flatten();
                let (user_bg, user_fg) = user_bubble_palette(private_bot, theme.is_dark());

                let element = match &message.from {
                    None if message.peer_from.is_some() => {
                        let peer = message.peer_from.as_ref().unwrap();
                        let responder_name = next_reply
                            .as_ref()
                            .and_then(|r| r.from.as_deref())
                            .and_then(|bid| members.iter().find(|b| b.id == bid).map(|b| b.name.as_str()))
                            .or_else(|| members.first().map(|b| b.name.as_str()))
                            .unwrap_or("Bot");
                        Some(self.render_incoming_peer_card(
                            chat_id,
                            ix,
                            peer,
                            &message,
                            next_reply.as_ref(),
                            responder_name,
                            cx,
                        ))
                    }
                    None if message.text.trim().is_empty() && message.images.is_empty() => None,
                    None => Some(self.render_bot_user_message(chat_id, ix, &message, user_bg, user_fg, cx)),
                    Some(bot) => self.render_bot_message(
                        chat_id,
                        ix,
                        &message,
                        members.iter().find(|b| &b.id == bot),
                        show_sender,
                        chat_machine.as_deref(),
                        chat_workspace.as_deref(),
                        cx,
                    ),
                };
                if let Some(element) = element {
                    container = container.child(div().when(ix > 0, |this| this.mt(px(gap_px))).child(element));
                }
                container.into_any_element()
            }
            GroupChatRow::Working { bot_id } => {
                let Some((is_group, chat_machine, chat_workspace, bot)) = ({
                    let s = self.s();
                    s.thread(chat_id).and_then(|thread| {
                        let group = thread.group.as_ref()?;
                        let bot = s.store.bot(bot_id)?.clone();
                        let is_group = thread.is_group_chat();
                        let chat_machine = thread.machine.clone();
                        let chat_workspace = if chat_machine.is_none() {
                            thread.chat_workspace()
                        } else {
                            group
                                .folder
                                .clone()
                                .or_else(|| thread.project.clone())
                                .or_else(|| {
                                    let device = chat_machine.as_deref()?;
                                    let bid = thread.bot.as_deref()?;
                                    self.resolve_remote_bot_workspace(device, bid, cx)
                                })
                        };
                        Some((is_group, chat_machine, chat_workspace, bot))
                    })
                }) else {
                    return container.into_any_element();
                };
                container
                    .child(self.render_bot_working(
                        chat_id,
                        &bot,
                        is_group,
                        chat_machine.as_deref(),
                        chat_workspace.as_deref(),
                        cx,
                    ))
                    .into_any_element()
            }
        }
    }

    /// A bot or group chat: what was said, who is answering, and the composer.
    pub(crate) fn render_group_chat(&mut self, id: u64, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if self.s().thread(id).and_then(|t| t.group.as_ref()).is_none() {
            return div().into_any_element();
        }
        self.sync_group_rows(id, cx);

        let rows = list(
            self.group_list.clone(),
            cx.processor(move |this: &mut Self, row_ix: usize, _window, cx| {
                div()
                    .w_full()
                    .flex()
                    .justify_center()
                    .child(this.render_group_row(id, row_ix, cx))
                    .into_any_element()
            }),
        )
        .size_full();

        let scroll_to_bottom = (!self.group_follow).then(|| {
            div()
                .absolute()
                .bottom(px(12.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    Button::new("bot-scroll-bottom")
                        .outline()
                        .rounded_full()
                        .w(px(34.))
                        .h(px(34.))
                        .p_0()
                        .bg(theme.background)
                        .shadow_sm()
                        .child(Icon::new(IconName::ArrowDown).size(ICON).text_color(theme.foreground))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.group_follow = true;
                            this.group_list.set_follow_mode(FollowMode::Tail);
                            cx.notify();
                        })),
                )
        });

        div()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(theme.background)
            .child(
                div()
                    .id("group-messages")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .child(rows)
                    .children(scroll_to_bottom),
            )
            .child(
                div()
                    .w_full()
                    .when_some(crate::style::composer_max(cx), |d, w| d.max_w(w))
                    .mx_auto()
                    .px(layout::SPACE_6)
                    .pb(layout::SPACE_4)
                    .pt(layout::SPACE_2)
                    .flex_none()
                    .child(self.composer_view.clone()),
            )
            .into_any_element()
    }

    fn render_group_intro(&self, title: &str, description: &str, members: &[Bot], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        div()
            .pt(px(48.))
            .pb(px(24.))
            .flex()
            .flex_col()
            .items_center()
            .gap(layout::SPACE_2)
            .child(stacked_avatars(members.iter(), px(48.), cx))
            .child(div().mt(layout::SPACE_2).text_size(rems(1.5)).font_weight(FontWeight::MEDIUM).child(display_title(title)))
            .when(!description.trim().is_empty(), |this| {
                this.child(div().max_w(px(480.)).text_size(TEXT).text_center().child(description.trim().to_string()))
            })
            .child(
                div()
                    .max_w(px(480.))
                    .text_size(TEXT)
                    .text_center()
                    .text_color(theme.muted_foreground)
                    .child(t("Every bot here can answer what you write. Mention one with @ to ask it alone; bots can mention each other to hand work on.")),
            )
            .child(
                div().mt(layout::SPACE_2).flex().flex_wrap().justify_center().gap(layout::SPACE_2).children(members.iter().map(|bot| {
                    div()
                        .px(layout::SPACE_2)
                        .py(px(4.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border)
                        .text_size(TEXT)
                        .child(bots::avatar(&bot.avatar, &bot.id, px(18.), cx))
                        .child(bot.name.clone())
                        .when(!bot.description.is_empty(), |this| {
                            this.child(div().max_w(px(180.)).truncate().text_color(theme.muted_foreground).child(bot.description.clone()))
                        })
                })),
            )
            .into_any_element()
    }

    /// Stream the reply as bubbles and show the current step below them.
    fn render_bot_working(
        &self,
        chat_id: u64,
        bot: &Bot,
        is_group: bool,
        machine: Option<&str>,
        workspace: Option<&Path>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let panel = cx.entity().downgrade();
        let state = self.s();
        let active = state
            .bot_active_turn(chat_id, &bot.id)
            .and_then(|(member_id, range)| state.thread(member_id).map(|member| (member, range)));

        let mut step_label = t("Working…").to_string();
        let mut live_bubbles: Vec<String> = Vec::new();
        let mut linked_images = Vec::new();
        let mut remote_images: Vec<super::AttachmentItem> = Vec::new();
        let mut approvals: Vec<AnyElement> = Vec::new();
        let mut live_exchanges: Vec<bots::PeerExchange> = Vec::new();
        let remote = machine.is_some();

        if let Some((member, range)) = active {
            if let Some(list) = state.active_peer_exchanges.get(&member.id) {
                live_exchanges = list.clone();
            }
            if let Some(slice) = member.items.get(range.clone()) {
                for (offset, item) in slice.iter().enumerate() {
                    if matches!(
                        item,
                        ChatItem::Approval { decision: None, .. } | ChatItem::Question { resolved_by: None, .. }
                    ) {
                        approvals.push(self.render_item(member.id, range.start + offset, item, false, cx));
                    }
                    for img in super::generated_tool_images(item) {
                        super::push_unique_file(&mut linked_images, img, remote);
                    }
                }
                let scope = super::TurnGenerationScope::from_slice(slice, None, None, true);
                live_bubbles = turn_bubbles(slice);
                if let Some(device) = machine {
                    let refs: Vec<&str> = live_bubbles.iter().map(String::as_str).collect();
                    self.collect_remote_generated_files(
                        device,
                        workspace,
                        &refs,
                        scope,
                        &mut remote_images,
                        None,
                        cx,
                    );
                    for item in &remote_images {
                        super::push_unique_file(&mut linked_images, item.target.clone(), true);
                    }
                }
                let mut ignored_files = Vec::new();
                prepare_reply_bubbles(
                    &mut live_bubbles,
                    workspace,
                    remote,
                    scope,
                    &mut linked_images,
                    &mut ignored_files,
                );
                step_label = live_bot_step_label(slice);
            }
        }
        drop(state);
        let mut live_image_items = self.resolve_attachment_items(&linked_images, machine, cx);
        for item in remote_images {
            if !live_image_items.iter().any(|existing| existing.target == item.target) {
                live_image_items.push(item);
            }
        }

        let avatar = bots::working_avatar(
            &bot.avatar,
            &bot.id,
            if is_group { px(20.) } else { px(24.) },
            SharedString::from(format!("working-avatar-{}", bot.id)),
            cx,
        );
        let step = div()
            .min_w_0()
            .truncate()
            .text_size(TEXT)
            .text_color(theme.muted_foreground)
            .child(ShimmerText::new(step_label).id(SharedString::from(format!("typing-{}", bot.id))));
        let status = div().max_w(relative(0.84)).py(px(2.));
        let (sender, status) = if is_group {
            (Some(bot_sender_identity(avatar, bot.name.clone(), cx)), status.child(step))
        } else {
            (None, status.flex().items_center().gap(px(8.)).child(avatar).child(step))
        };

        div()
            .id(SharedString::from(format!("group-active-{}", bot.id)))
            .mt(px(14.))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(8.))
            .children(sender)
            .when(!live_exchanges.is_empty(), |this| {
                this.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(px(6.))
                        .children(
                            live_exchanges
                                .iter()
                                .enumerate()
                                .map(|(ex_ix, ex)| self.render_peer_exchange_card(ex, &format!("live-{}", bot.id), ex_ix, cx)),
                        ),
                )
            })
            .when(!live_bubbles.is_empty(), |this| {
                this.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .items_start()
                        .gap(px(6.))
                        .children(live_bubbles.into_iter().enumerate().map(|(seg_ix, segment)| {
                            render_markdown_bubble(
                                SharedString::from(format!("bot-live-{}-{seg_ix}", bot.id)),
                                &segment,
                                false,
                                machine.map(str::to_string),
                                workspace,
                                panel.clone(),
                                cx,
                            )
                        })),
                )
            })
            .when(!live_image_items.is_empty(), |this| {
                this.child(super::render_attachment_items(
                    "bot-live-linked-image",
                    0,
                    &live_image_items,
                    false,
                    (360., 260.),
                    machine.map(str::to_string),
                    panel.clone(),
                    &theme,
                ))
            })
            .child(status)
            .when(!approvals.is_empty(), |this| {
                this.child(
                    div()
                        .w_full()
                        .max_w(relative(0.84))
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .children(approvals),
                )
            })
            .into_any_element()
    }

    /// Collapsible DouChat-style card for an *incoming* private message received
    /// in a bot's 1-on-1 chat, symmetrically mirroring [`Self::render_peer_exchange_card`].
    #[allow(clippy::too_many_arguments)]
    fn render_incoming_peer_card(
        &self,
        chat_id: u64,
        ix: usize,
        peer: &bots::PeerSender,
        incoming: &GroupMessage,
        reply: Option<&GroupMessage>,
        responder_name: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let card_key = format!("incoming-{chat_id}-{ix}");
        let collapsed = self.collapsed_peer_cards.contains(&card_key);
        let toggle_key = card_key.clone();
        let from_avatar = peer.avatar.as_deref().unwrap_or("🤖");
        let from_seed = peer.bot_id.as_deref().unwrap_or(peer.name.as_str());
        let sender_chat_id = peer.bot_id.as_deref().and_then(|bid| {
            self.s()
                .store
                .threads
                .iter()
                .find(|t| t.is_bot_chat() && t.bot.as_deref() == Some(bid))
                .map(|t| t.id)
        });

        div()
            .id(SharedString::from(format!("peer-in-card-{chat_id}-{ix}")))
            .w_full()
            .max_w(relative(0.84))
            .min_w_0()
            .p(px(10.))
            .rounded(px(14.))
            .bg(theme.secondary.opacity(0.55))
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .id(SharedString::from(format!("peer-in-toggle-{chat_id}-{ix}")))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .hover(|this| this.text_color(theme.foreground))
                    .child(Icon::new(IconName::Lock).size(px(12.)))
                    .child(tf("Private message from {name}", &[("name", peer.name.clone())]))
                    .child(Icon::new(if collapsed { IconName::ChevronRight } else { IconName::ChevronDown }).size(px(12.)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.collapsed_peer_cards.remove(&toggle_key) {
                            this.collapsed_peer_cards.insert(toggle_key.clone());
                        }
                        cx.notify();
                    })),
            )
            .when(!collapsed, |this| {
                let from_row = div()
                    .id(SharedString::from(format!("peer-in-jump-{chat_id}-{ix}")))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .when(sender_chat_id.is_some(), |el| {
                        el.cursor_pointer().hover(|h| h.text_color(theme.foreground))
                    })
                    .child(t("From"))
                    .child(bots::avatar(from_avatar, from_seed, px(18.), cx))
                    .child(div().font_weight(FontWeight::MEDIUM).text_color(theme.foreground).child(peer.name.clone()))
                    .when_some(sender_chat_id, |el, cid| {
                        el.on_click(cx.listener(move |this, _, window, cx| {
                            this.select_thread(cid, window, cx);
                        }))
                    });

                let reply_block = match reply {
                    Some(rep) if rep.error => div()
                        .w_full()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(theme.danger.opacity(0.08))
                        .text_xs()
                        .text_color(theme.danger)
                        .child(tf("↳ {name} failed: {error}", &[("name", responder_name.to_string()), ("error", rep.text.clone())])),
                    Some(rep) => {
                        let clean = bots::strip_bubble_tags(&super::without_control_lines_for_bubbles(&rep.text));
                        div()
                            .w_full()
                            .px(px(10.))
                            .py(px(8.))
                            .rounded(px(10.))
                            .bg(theme.secondary.opacity(0.45))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(tf("↳ {name} replied", &[("name", responder_name.to_string())])),
                            )
                            .child(
                                div()
                                    .text_size(TEXT)
                                    .line_height(relative(1.5))
                                    .text_color(theme.foreground)
                                    .child(gpui_kit::base::SelectableText::new(
                                        SharedString::from(format!("peer-in-reply-{chat_id}-{ix}")),
                                        clean,
                                    )),
                            )
                    }
                    None => div()
                        .w_full()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(theme.secondary.opacity(0.35))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(tf("↳ Waiting for {name}…", &[("name", responder_name.to_string())])),
                };

                this.child(
                    div()
                        .w_full()
                        .p(px(10.))
                        .rounded(px(10.))
                        .bg(theme.background)
                        .border_1()
                        .border_color(theme.border.opacity(0.7))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(from_row)
                        .child(
                            div()
                                .text_size(TEXT)
                                .line_height(relative(1.5))
                                .text_color(theme.foreground)
                                .child(gpui_kit::base::SelectableText::new(
                                    SharedString::from(format!("peer-in-query-{chat_id}-{ix}")),
                                    incoming.text.clone(),
                                )),
                        )
                        .child(reply_block),
                )
            })
            .into_any_element()
    }

    fn render_bot_user_message(
        &self,
        chat_id: u64,
        ix: usize,
        message: &GroupMessage,
        bubble_bg: Hsla,
        bubble_fg: Hsla,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let copy_key = (chat_id, ix);
        let copied = self.copied == Some(copy_key);
        let text = message.text.clone();
        let has_text = !text.trim().is_empty();
        let images = message.images.clone();
        let task = message.task.clone();
        let im_source = message.im_source.clone();
        let row_group = SharedString::from(format!("bot-user-row-{ix}"));

        let hover_actions = (has_text || !images.is_empty()).then(|| {
            let resend_text = text.clone();
            let resend_images = images.clone();
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(2.))
                .invisible()
                .group_hover(row_group.clone(), |this| this.visible())
                .when(has_text, |this| {
                    let copy_text = text.clone();
                    this.child(
                        Button::new(("copy-bot-user-message", ix))
                            .ghost()
                            .small()
                            .text_color(theme.muted_foreground)
                            .app_icon(if copied { IconName::Check } else { IconName::Copy })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                                this.copied = Some(copy_key);
                                cx.notify();
                            }))
                            .app_tooltip(t("Copy")),
                    )
                })
                .child(
                    Button::new(("resend-bot-user-message", ix))
                        .ghost()
                        .small()
                        .text_color(theme.muted_foreground)
                        .app_icon(IconName::RotateCcw)
                        .accessibility_label(t("Resend"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let (machine, _) = this.thread_location(chat_id);
                            this.attachments.clone_from(&resend_images);
                            this.remote_attachments.clear();
                            if let Some(device) = machine {
                                for path in &this.attachments {
                                    this.remote_attachments.insert(path.clone(), device.clone());
                                }
                            }
                            this.composer.update(cx, |composer, cx| {
                                composer.set_value(resend_text.clone(), window, cx);
                                composer.focus(window, cx);
                            });
                            cx.notify();
                        }))
                        .app_tooltip(t("Resend")),
                )
        });

        div()
            .id(("bot-user-message", ix))
            .group(row_group)
            .w_full()
            .flex()
            .flex_col()
            .items_end()
            .gap(layout::SPACE_2)
            .when_some(im_source, |this, src| {
                let channel = src.channel_label();
                let label = if !src.sender_name.trim().is_empty() && src.channel != "wechat" {
                    format!("{} · {}", src.sender_name.trim(), channel)
                } else {
                    format!("{} · {}", t("You"), channel)
                };
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_size(rems(0.78))
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
            })
            .when_some(task, |this, task_id| {
                let title = self.s().store.tasks.iter().find(|t| t.id == task_id).map(|t| t.title.clone());
                this.child(
                    div()
                        .id(("bot-user-task", ix))
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .cursor_pointer()
                        .hover(|this| this.text_color(theme.foreground))
                        .child(Icon::new(IconName::CalendarClock).size(ICON))
                        .child(match title {
                            Some(title) => tf("Scheduled task · {title}", &[("title", title)]),
                            None => t("Scheduled task (deleted)").to_string(),
                        })
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(super::AgentPanelEvent::OpenTask(task_id.clone())))),
                )
            })
            .when(!images.is_empty(), |this| {
                let (machine, _) = self.thread_location(chat_id);
                let resolved = self.resolve_attachment_items(&images, machine.as_deref(), cx);
                this.child(super::render_attachment_items(
                    "bot-user-image",
                    ix,
                    &resolved,
                    true,
                    (360., 260.),
                    machine,
                    cx.entity().downgrade(),
                    &theme,
                ))
            })
            .when(has_text, |this| {
                this.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(6.))
                        .children(hover_actions)
                        .child(
                            div()
                                .max_w(relative(0.80))
                                .px(px(16.))
                                .py(px(9.))
                                .rounded(px(18.))
                                .bg(bubble_bg)
                                .text_color(bubble_fg)
                                .text_size(TEXT)
                                .line_height(relative(1.55))
                                .child(gpui_kit::base::SelectableText::new(("bot-user-text", ix), text.clone())),
                        ),
                )
            })
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_bot_message(
        &self,
        chat_id: u64,
        ix: usize,
        message: &GroupMessage,
        bot: Option<&Bot>,
        show_sender: bool,
        machine: Option<&str>,
        workspace: Option<&Path>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        let panel = cx.entity().downgrade();
        let state = self.s();
        let is_group_chat = state.thread(chat_id).is_some_and(Thread::is_group_chat);
        let bot_id_for_err = bot.map(|b| b.id.clone());
        let remote = machine.is_some();
        let source = state.bot_reply_turn(chat_id, message).and_then(|(id, range)| {
            state.thread(id).map(|member| (member, range))
        });
        let (mut images, mut file_cards, duration_ms, scope) = source
            .as_ref()
            .and_then(|(member, range)| member.items.get(range.clone()))
            .map(|slice| {
                let mut imgs = Vec::new();
                let mut files = Vec::new();
                let mut ms = None;
                for item in slice {
                    match item {
                        ChatItem::Tool { .. } => {
                            for img in super::generated_tool_images(item) {
                                super::push_unique_file(&mut imgs, img, remote);
                            }
                            super::collect_written_file_from_item(item, workspace, remote, &mut files);
                        }
                        ChatItem::TurnEnd { ms: turn_ms, .. } => ms = *turn_ms,
                        _ => {}
                    }
                }
                let scope = super::TurnGenerationScope::from_slice(slice, Some(message.at), ms, false);
                (imgs, files, ms, scope)
            })
            .unwrap_or_default();
        for image in &message.images {
            if !images.contains(image) {
                images.push(image.clone());
            }
        }

        let is_error = message.error || crate::threads::provider_error(&message.text).is_some();
        let (mut bubbles, full_copy_text) = if is_error {
            let err = if message.error {
                super::display_error(&message.text)
            } else {
                crate::threads::provider_error(&message.text).unwrap_or_default()
            };
            let trimmed = err.trim().to_string();
            let list = if trimmed.is_empty() { Vec::new() } else { vec![trimmed.clone()] };
            (list, trimmed)
        } else {
            let from_turn = source
                .as_ref()
                .and_then(|(member, range)| member.items.get(range.clone()))
                .map(turn_bubbles)
                .filter(|parts| !parts.is_empty());
            match from_turn {
                Some(parts) => {
                    let clean = parts.join("\n\n");
                    (parts, clean)
                }
                None => {
                    let raw = super::without_control_lines_for_bubbles(&message.text);
                    let bubbles = bots::split_bubbles(&raw);
                    let clean = bots::strip_bubble_tags(&raw);
                    (bubbles, clean)
                }
            }
        };
        let mut remote_images: Vec<super::AttachmentItem> = Vec::new();
        if !is_error {
            if let Some(device) = machine {
                let refs: Vec<&str> = bubbles.iter().map(String::as_str).collect();
                self.collect_remote_generated_files(
                    device,
                    workspace,
                    &refs,
                    scope,
                    &mut remote_images,
                    Some(&mut file_cards),
                    cx,
                );
                for item in &remote_images {
                    super::push_unique_file(&mut images, item.target.clone(), true);
                }
            }
            prepare_reply_bubbles(&mut bubbles, workspace, remote, scope, &mut images, &mut file_cards);
        }
        let mut image_items = self.resolve_attachment_items(&images, machine, cx);
        for item in remote_images {
            if !image_items.iter().any(|existing| existing.target == item.target) {
                image_items.push(item);
            }
        }
        let has_text = !bubbles.is_empty();
        // Keep the work fold for turns that produced only tool activity.
        let fallback_work = (!has_text && image_items.is_empty() && file_cards.is_empty())
            .then(|| {
                source.as_ref().and_then(|(member, range)| {
                    self.render_member_work(member, range.clone(), false, cx)
                })
            })
            .flatten();
        drop(state);
        if !has_text
            && image_items.is_empty()
            && file_cards.is_empty()
            && fallback_work.is_none()
            && message.direct_messages.is_empty()
        {
            return None;
        }

        let total_bubbles = bubbles.len();
        let timestamp_label = clock_time(message.at);
        let meta_label = match duration_ms {
            Some(ms) if ms >= 1000 => format!("{} · {}", timestamp_label, super::worked_for(Some(ms))),
            _ => timestamp_label,
        };

        let image_strip = (!image_items.is_empty()).then(|| {
            super::render_attachment_items(
                "bot-tool-image",
                ix,
                &image_items,
                false,
                (360., 260.),
                machine.map(str::to_string),
                panel.clone(),
                &theme,
            )
        });
        let file_card_strip = (!file_cards.is_empty()).then(|| {
            div().w_full().max_w(relative(0.84)).child(super::render_file_cards(
                "bot-file-card",
                ix,
                &file_cards,
                machine.map(str::to_string),
                workspace,
                panel.clone(),
                &theme,
            ))
        });

        let bubble_stack = has_text.then(|| {
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(6.))
                .children(bubbles.into_iter().enumerate().map(|(seg_ix, segment)| {
                    let row_group = SharedString::from(format!("bot-b-{ix}-{seg_ix}"));
                    let copy_key = (chat_id, 100_000 + ix * 64 + seg_ix);
                    let copied = self.copied == Some(copy_key);
                    let seg_copy = segment.clone();
                    let menu_seg_copy = segment.clone();
                    let menu_full_copy = full_copy_text.clone();
                    let menu_meta = meta_label.clone();
                    let panel_for_menu = panel.clone();

                    let err_bot_id = bot_id_for_err.clone();
                    let err_cloud_provider = err_bot_id
                        .as_deref()
                        .and_then(|id| self.s().store.bot(id).and_then(|b| b.cloud_provider().map(str::to_string)))
                        .or_else(|| {
                            (!is_group_chat)
                                .then(|| self.active_bot().and_then(|b| b.cloud_provider().map(str::to_string)))
                                .flatten()
                        });
                    let is_cloud_err = err_cloud_provider.is_some();
                    let is_grok_err = err_cloud_provider.as_deref() == Some(crate::grok_bot::PROVIDER);
                    let is_grok_no_reply = !is_error
                        && is_grok_err
                        && crate::grok_bot::is_forwarded_no_reply_message(&segment);
                    let bubble: AnyElement = if is_error {
                        let is_interrupted = super::is_interrupted_error(&segment);
                        let show_cloud_settings = !is_interrupted && is_cloud_err;
                        let show_switch = !is_interrupted && (!is_group_chat || err_bot_id.is_some());
                        let display_err = crate::i18n::translate(&segment);
                        div()
                            .max_w(relative(0.80))
                            .px(px(14.))
                            .py(px(10.))
                            .rounded(px(16.))
                            .bg(theme.danger.opacity(0.1))
                            .border_1()
                            .border_color(theme.danger.opacity(0.3))
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap(layout::SPACE_2)
                            .child(
                                div()
                                    .w_full()
                                    .text_size(TEXT)
                                    .line_height(relative(1.55))
                                    .text_color(theme.danger)
                                    .child(gpui_kit::base::SelectableText::new(
                                        ("bot-err", ix * 64 + seg_ix),
                                        display_err,
                                    )),
                            )
                            .when(show_cloud_settings, |this| {
                                let label = if is_grok_err {
                                    t("Configure Grok Bot")
                                } else {
                                    t("Configure Cloud Agent")
                                };
                                let target_machine = machine.map(str::to_string);
                                this.child(
                                    Button::new(("bot-err-cloud-settings", ix * 64 + seg_ix))
                                        .outline()
                                        .small()
                                        .text_color(theme.foreground)
                                        .app_icon(IconName::Settings)
                                        .app_label(label)
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            if is_grok_err {
                                                cx.emit(super::AgentPanelEvent::OpenGrokBotSettings(target_machine.clone()));
                                            } else {
                                                cx.emit(super::AgentPanelEvent::OpenCloudAgentSettings(target_machine.clone()));
                                            }
                                        })),
                                )
                            })
                            .when(!is_cloud_err && show_switch, |this| {
                                this.child(
                                    Button::new(("bot-err-switch-model", ix * 64 + seg_ix))
                                        .outline()
                                        .small()
                                        .text_color(theme.foreground)
                                        .app_icon(IconName::ArrowLeftRight)
                                        .app_label(t("Switch agent and model"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if is_group_chat {
                                                if let Some(id) = err_bot_id.clone() {
                                                    this.open_bot_dialog(Some(id), window, cx);
                                                }
                                            } else {
                                                this.request_model_picker(window, cx);
                                            }
                                        })),
                                )
                            })
                            .into_any_element()
                    } else if is_grok_no_reply {
                        let prompt_copy_key = (chat_id, 200_000 + ix * 64 + seg_ix);
                        let prompt_copied = self.copied == Some(prompt_copy_key);
                        div()
                            .max_w(relative(0.80))
                            .px(px(14.))
                            .py(px(10.))
                            .rounded(px(16.))
                            .bg(theme.secondary.opacity(0.6))
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap(layout::SPACE_2)
                            .child(
                                div()
                                    .w_full()
                                    .text_size(TEXT)
                                    .line_height(relative(1.55))
                                    .text_color(theme.foreground)
                                    .child(gpui_kit::base::SelectableText::new(
                                        ("grok-no-reply", ix * 64 + seg_ix),
                                        t(crate::grok_bot::FORWARDED_NO_REPLY_MESSAGE),
                                    )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Button::new(("grok-copy-reply-prompt", ix * 64 + seg_ix))
                                            .outline()
                                            .small()
                                            .text_color(theme.foreground)
                                            .app_icon(if prompt_copied { IconName::Check } else { IconName::Copy })
                                            .app_label(if prompt_copied {
                                                t("Copied")
                                            } else {
                                                t("Copy auto-reply prompt")
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    crate::grok_bot::reply_rule_prompt(),
                                                ));
                                                this.copied = Some(prompt_copy_key);
                                                cx.notify();
                                                cx.spawn(async move |this, cx| {
                                                    cx.background_executor()
                                                        .timer(std::time::Duration::from_millis(2000))
                                                        .await;
                                                    this.update(cx, |this, cx| {
                                                        if this.copied == Some(prompt_copy_key) {
                                                            this.copied = None;
                                                            cx.notify();
                                                        }
                                                    })
                                                    .ok();
                                                })
                                                .detach();
                                            })),
                                    )
                                    .child({
                                        let target_machine = machine.map(str::to_string);
                                        Button::new(("grok-no-reply-settings", ix * 64 + seg_ix))
                                            .ghost()
                                            .small()
                                            .text_color(theme.muted_foreground)
                                            .app_icon(IconName::Settings)
                                            .app_label(t("Configure Grok Bot"))
                                            .on_click(cx.listener(move |_, _, _, cx| {
                                                cx.emit(super::AgentPanelEvent::OpenGrokBotSettings(target_machine.clone()));
                                            }))
                                    }),
                            )
                            .into_any_element()
                    } else {
                        render_markdown_bubble(
                            ("bot-bubble", ix * 64 + seg_ix),
                            &segment,
                            true,
                            machine.map(str::to_string),
                            workspace,
                            panel.clone(),
                            cx,
                        )
                        .into_any_element()
                    };

                    div()
                        .id(("bot-bubble-row", ix * 64 + seg_ix))
                        .group(row_group.clone())
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(bubble)
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(2.))
                                .invisible()
                                .group_hover(row_group, |this| this.visible())
                                .child(
                                    Button::new(("copy-bot-bubble", ix * 64 + seg_ix))
                                        .ghost()
                                        .small()
                                        .text_color(theme.muted_foreground)
                                        .app_icon(if copied { IconName::Check } else { IconName::Copy })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(seg_copy.clone()));
                                            this.copied = Some(copy_key);
                                            cx.notify();
                                        }))
                                        .app_tooltip(t("Copy")),
                                )
                                .child(
                                    Button::new(("more-bot-bubble", ix * 64 + seg_ix))
                                        .ghost()
                                        .small()
                                        .text_color(theme.muted_foreground)
                                        .app_icon(IconName::Ellipsis)
                                        .dropdown_menu(move |menu, _, _| {
                                            let seg = menu_seg_copy.clone();
                                            let full = menu_full_copy.clone();
                                            let p1 = panel_for_menu.clone();
                                            let p2 = panel_for_menu.clone();
                                            let menu = menu.item(
                                                crate::style::menu_item_with_icon(t("Copy"), IconName::Copy).on_click(
                                                    move |_, _, cx| {
                                                        cx.write_to_clipboard(ClipboardItem::new_string(seg.clone()));
                                                        let _ = p1.update(cx, |this, cx| {
                                                            this.copied = Some(copy_key);
                                                            cx.notify();
                                                        });
                                                    },
                                                ),
                                            );
                                            let menu = if total_bubbles > 1 {
                                                menu.item(
                                                    crate::style::menu_item_with_icon(t("Copy full reply"), IconName::Copy)
                                                        .on_click(move |_, _, cx| {
                                                            cx.write_to_clipboard(ClipboardItem::new_string(full.clone()));
                                                            let _ = p2.update(cx, |this, cx| {
                                                                this.copied = Some(copy_key);
                                                                cx.notify();
                                                            });
                                                        }),
                                                )
                                            } else {
                                                menu
                                            };
                                            menu.separator().label(menu_meta.clone())
                                        }),
                                ),
                        )
                }))
        });

        let peer_cards = (!message.direct_messages.is_empty()).then(|| {
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(6.))
                .children(
                    message
                        .direct_messages
                        .iter()
                        .enumerate()
                        .map(|(ex_ix, ex)| self.render_peer_exchange_card(ex, &format!("msg-{ix}"), ex_ix, cx)),
                )
        });

        let row = div()
            .id(("group-message", ix))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(6.))
            .when(show_sender, |this| this.child(bot_sender_header(bot, cx)))
            .children(peer_cards)
            .when_some(fallback_work, |this, work| {
                this.child(div().w_full().max_w(relative(0.80)).min_w_0().child(work))
            })
            .children(bubble_stack)
            .children(image_strip)
            .children(file_card_strip);
        Some(row.into_any_element())
    }

    /// Collapsible DouChat-style card showing a private peer message sent during
    /// a bot's turn (both the outgoing request and the peer's reply).
    fn render_peer_exchange_card(
        &self,
        exchange: &bots::PeerExchange,
        key_prefix: &str,
        idx: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let collapsed = self.collapsed_peer_cards.contains(&exchange.id);
        let toggle_id = exchange.id.clone();
        let target_chat_id = exchange.target_chat_id;
        let to_avatar = exchange.to_avatar.as_deref().unwrap_or("🤖");
        let to_seed = exchange.to_bot_id.as_deref().unwrap_or(exchange.to_name.as_str());
        let card_id = SharedString::from(format!("peer-card-{key_prefix}-{idx}-{}", exchange.id));

        div()
            .id(card_id)
            .w_full()
            .max_w(relative(0.84))
            .min_w_0()
            .p(px(10.))
            .rounded(px(14.))
            .bg(theme.secondary.opacity(0.55))
            .border_1()
            .border_color(theme.border)
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .id(SharedString::from(format!("peer-toggle-{key_prefix}-{idx}-{}", exchange.id)))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .cursor_pointer()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .hover(|this| this.text_color(theme.foreground))
                    .child(Icon::new(IconName::Lock).size(px(12.)))
                    .child(tf("Sent private message to {name}", &[("name", exchange.to_name.clone())]))
                    .child(Icon::new(if collapsed { IconName::ChevronRight } else { IconName::ChevronDown }).size(px(12.)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.collapsed_peer_cards.remove(&toggle_id) {
                            this.collapsed_peer_cards.insert(toggle_id.clone());
                        }
                        cx.notify();
                    })),
            )
            .when(!collapsed, |this| {
                let to_row = div()
                    .id(SharedString::from(format!("peer-jump-{key_prefix}-{idx}-{}", exchange.id)))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .when(target_chat_id.is_some(), |el| {
                        el.cursor_pointer().hover(|h| h.text_color(theme.foreground))
                    })
                    .child(t("To"))
                    .child(bots::avatar(to_avatar, to_seed, px(18.), cx))
                    .child(div().font_weight(FontWeight::MEDIUM).text_color(theme.foreground).child(exchange.to_name.clone()))
                    .when_some(target_chat_id, |el, cid| {
                        el.on_click(cx.listener(move |this, _, window, cx| {
                            this.select_thread(cid, window, cx);
                        }))
                    });

                let reply_block = match (&exchange.reply, &exchange.error) {
                    (Some(reply), None) => div()
                        .w_full()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(theme.secondary.opacity(0.45))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(tf("↳ {name} replied", &[("name", exchange.to_name.clone())])),
                        )
                        .child(
                            div()
                                .text_size(TEXT)
                                .line_height(relative(1.5))
                                .text_color(theme.foreground)
                                .child(gpui_kit::base::SelectableText::new(
                                    SharedString::from(format!("peer-reply-{key_prefix}-{idx}-{}", exchange.id)),
                                    reply.clone(),
                                )),
                        ),
                    (_, Some(err)) => div()
                        .w_full()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(theme.danger.opacity(0.08))
                        .text_xs()
                        .text_color(theme.danger)
                        .child(tf("↳ {name} failed: {error}", &[("name", exchange.to_name.clone()), ("error", err.clone())])),
                    (None, None) => div()
                        .w_full()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(10.))
                        .bg(theme.secondary.opacity(0.35))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(tf("↳ Waiting for {name}…", &[("name", exchange.to_name.clone())])),
                };

                this.child(
                    div()
                        .w_full()
                        .p(px(10.))
                        .rounded(px(10.))
                        .bg(theme.background)
                        .border_1()
                        .border_color(theme.border.opacity(0.7))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(to_row)
                        .child(
                            div()
                                .text_size(TEXT)
                                .line_height(relative(1.5))
                                .text_color(theme.foreground)
                                .child(gpui_kit::base::SelectableText::new(
                                    SharedString::from(format!("peer-query-{key_prefix}-{idx}-{}", exchange.id)),
                                    exchange.query.clone(),
                                )),
                        )
                        .child(reply_block),
                )
            })
            .into_any_element()
    }

    /// Show matching mention targets above the composer without moving the chat.
    pub(crate) fn with_mention_menu(
        &self,
        thread: Option<&Thread>,
        composer: AnyElement,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let group = thread.filter(|t| t.is_group_chat()).and_then(|t| t.group.as_ref());
        let (Some(group), Some(selected)) = (group, self.mention_selection) else { return composer };
        let input = self.composer.read(cx);
        if !self.composer_focus_handle(cx).is_focused(window)
            || input.selected_range() != (input.cursor()..input.cursor())
        {
            return composer;
        }
        let text = input.value();
        let Some((_, query)) = mention_query(&text, input.cursor()) else { return composer };
        let query = query.to_lowercase();
        let theme = cx.theme().clone();
        let s = self.s();
        let everyone = t("Everyone");
        let mut options = Vec::new();
        if everyone.to_lowercase().contains(&query) || "all".starts_with(&query) || "everyone".starts_with(&query) {
            options.push((
                everyone,
                "all",
                div()
                    .size(px(20.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(theme.secondary)
                    .child(Icon::new(IconName::AtSign).size(px(13.)).text_color(theme.muted_foreground)),
            ));
        }
        for bot in group.bots.iter().filter_map(|id| s.store.bot(id)) {
            if bot.name.to_lowercase().contains(&query) {
                options.push((bot.name.as_str(), bot.name.as_str(), bots::avatar(&bot.avatar, &bot.id, px(20.), cx)));
            }
        }
        if options.is_empty() {
            return composer;
        }
        let last = options.len() - 1;
        let selected = selected.min(last);
        let target = options[selected].1.to_string();
        let menu = div()
            .absolute()
            .left(px(44.))
            .bottom(relative(1.))
            .mb(layout::SPACE_1)
            .w(px(260.))
            .max_w(relative(0.8))
            .p_1()
            .flex()
            .flex_col()
            .rounded(layout::RADIUS)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow_md()
            .occlude()
            .children(options.into_iter().enumerate().map(|(index, (label, handle, avatar))| {
                let label = label.to_string();
                let handle = handle.to_string();
                Button::new(("mention-target", index))
                    .ghost()
                    .tab_stop(false)
                    .w_full()
                    .h(px(32.))
                    .px_2()
                    .when(index == selected, |button| button.bg(theme.list_active))
                    .accessibility_label(label.clone())
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_2)
                            .child(avatar)
                            .child(div().min_w_0().truncate().text_size(TEXT).child(label)),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.insert_mention(&handle, window, cx)))
            }));

        div()
            .relative()
            .w_full()
            .child(composer)
            .child(deferred(menu))
            .capture_action(cx.listener(move |this, _: &MoveUp, _, cx| {
                cx.stop_propagation();
                this.mention_selection = Some(selected.saturating_sub(1));
                this.notify_composer(cx);
            }))
            .capture_action(cx.listener(move |this, _: &MoveDown, _, cx| {
                cx.stop_propagation();
                this.mention_selection = Some((selected + 1).min(last));
                this.notify_composer(cx);
            }))
            .capture_action(cx.listener(move |this, _: &Escape, _, cx| {
                cx.stop_propagation();
                this.mention_selection = None;
                this.composer_mention_active = false;
                this.notify_composer(cx);
            }))
            .capture_action(cx.listener(move |this, enter: &Enter, window, cx| {
                if !enter.secondary && !enter.shift {
                    cx.stop_propagation();
                    this.insert_mention(&target, window, cx);
                }
            }))
            .into_any_element()
    }

    fn insert_mention(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.composer.read(cx);
        let text = input.value();
        let Some((mut range, _)) = mention_query(&text, input.cursor()) else { return };
        if text[range.end..].starts_with(' ') {
            range.end += 1;
        }
        self.mention_selection = None;
        self.composer_mention_active = false;
        self.composer.update(cx, |composer, cx| {
            composer.set_selected_range(range, cx);
            composer.replace(format!("@{name} "), window, cx);
        });
        self.notify_composer(cx);
    }
}

pub(super) fn has_mention_query(text: &str, cursor: usize) -> bool {
    mention_query(text, cursor).is_some()
}

/// The mention being typed before the caret, with its range in UTF-8 bytes.
fn mention_query(text: &str, cursor: usize) -> Option<(Range<usize>, &str)> {
    let prefix = text.get(..cursor)?;
    let (at, marker) = prefix.char_indices().rev().find(|&(_, c)| matches!(c, '@' | '＠'))?;
    // Match the router's boundary and keep email addresses out of the menu.
    if prefix[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.') {
        return None;
    }
    let query = &prefix[at + marker.len_utf8()..];
    (!query.contains(char::is_whitespace)).then_some((at..cursor, query))
}

/// User bubble background + foreground colors, matching the active bot's theme
/// color (falling back to Grok-style blue for group chats and legacy emojis).
fn user_bubble_palette(bot: Option<&Bot>, dark: bool) -> (Hsla, Hsla) {
    let white: Hsla = rgb(0xffffff).into();
    let ink: Hsla = rgb(0x18181b).into();
    let default_blue: Hsla = rgb(0x1d7cf2).into();
    let Some((_, color)) = bot.and_then(|b| crate::bot_avatars::parse(&b.avatar)) else {
        return (default_blue, white);
    };
    match color.id {
        "yellow" => (rgb(color.rgb).into(), ink),
        "ink" => (rgb(if dark { 0x3f3f46 } else { 0x18181b }).into(), white),
        "blue" => (default_blue, white),
        _ => (rgb(color.rgb).into(), white),
    }
}

/// Compact sender identity shown above a bot's bubbles in a group chat.
fn bot_sender_header(bot: Option<&Bot>, cx: &App) -> Div {
    let (avatar, id, name) = bot.map_or(("❔", "removed", t("Removed bot")), |b| {
        (b.avatar.as_str(), b.id.as_str(), b.name.as_str())
    });
    bot_sender_identity(bots::avatar(avatar, id, px(20.), cx), name.to_owned(), cx)
}

fn bot_sender_identity(avatar: impl IntoElement, name: String, cx: &App) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(avatar)
        .child(
            div()
                .text_size(rems(0.88))
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground)
                .child(name),
        )
}

/// Concise, dynamically updating status for an active bot turn. Inspects the
/// latest chronological event first so the label transitions naturally across
/// thinking, specific tool actions, analyzing results and replying.
fn live_bot_step_label(items: &[ChatItem]) -> String {
    // 1. Any currently running tool takes priority.
    if let Some((title, detail)) = items.iter().rev().find_map(|item| match item {
        ChatItem::Tool { title, detail, status: ToolStatus::Running, .. } => {
            Some((title.as_str(), detail.as_deref()))
        }
        _ => None,
    }) {
        return describe_running_tool(title, detail);
    }

    // 2. Otherwise inspect the newest meaningful item in the turn so finished
    // tools don't keep showing a stale "Running" label.
    for item in items.iter().rev() {
        match item {
            ChatItem::Assistant(text) if !text.trim().is_empty() && !bots::is_pass(text) => {
                return t("Replying…").to_string();
            }
            ChatItem::Thinking(text) => {
                if let Some(summary) = latest_thinking_summary(text) {
                    return clip_step(&summary, 40);
                }
                return t("Thinking…").to_string();
            }
            ChatItem::Plan(entries) => {
                if let Some(step) = active_plan_step(entries) {
                    return clip_step(step, 40);
                }
            }
            ChatItem::Tool { .. } => {
                if let Some(step) = items.iter().rev().find_map(|i| match i {
                    ChatItem::Plan(entries) => active_plan_step(entries),
                    _ => None,
                }) {
                    return clip_step(step, 40);
                }
                return t("Analyzing results…").to_string();
            }
            _ => {}
        }
    }

    t("Thinking…").to_string()
}

fn active_plan_step(entries: &[crate::threads::PlanEntry]) -> Option<&str> {
    entries
        .iter()
        .find(|e| matches!(e.status.as_str(), "in_progress" | "running" | "active"))
        .map(|e| e.content.trim())
        .filter(|s| !s.is_empty())
}

/// Extract the latest bold/heading summary phrase from a thinking stream
/// (e.g. `**Checking Downloads folder**` or `### Listing files`).
fn latest_thinking_summary(text: &str) -> Option<String> {
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("**").and_then(|s| s.strip_suffix("**")) {
            let inner = rest.trim().trim_end_matches(|c| c == ':' || c == '：');
            if !inner.is_empty() && inner.chars().count() <= 60 {
                return Some(inner.to_string());
            }
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
            let heading = trimmed[hashes + 1..].trim();
            if !heading.is_empty() {
                return Some(heading.to_string());
            }
        }
    }
    None
}

fn describe_running_tool(title: &str, detail: Option<&str>) -> String {
    if title == "Run" {
        return summarize_shell_step(detail);
    }
    let brief_detail: Option<String> = match title {
        "Read" | "Edit" | "View image" => detail
            .and_then(|d| d.lines().next())
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .and_then(|d| crate::paths::remote_file_name(std::path::Path::new(d))),
        _ => detail
            .and_then(|d| d.lines().next())
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(|d| clip_step(d, 26)),
    };
    let (_, line) = super::tool_line(title, brief_detail.as_deref(), true, None);
    if !line.trim().is_empty() {
        clip_step(line.trim(), 44)
    } else {
        t("Working…").to_string()
    }
}

/// Turn a shell command line into a concise, human-friendly step description
/// without dumping raw flags or long pipelines.
fn summarize_shell_step(detail: Option<&str>) -> String {
    let Some(raw) = detail.and_then(|d| d.lines().next()).map(str::trim).filter(|d| !d.is_empty()) else {
        return super::tool_line("Run", None, true, None).1;
    };
    // Look at the leading command segment before any pipe/chain.
    let seg = raw.split(&['|', ';'][..]).next().unwrap_or(raw).trim();
    let seg = seg.split("&&").next().unwrap_or(seg).trim();
    let mut tokens = seg.split_whitespace();
    // Skip leading `cd ...` or env assignments like `FOO=1`.
    let mut cmd = tokens.next().unwrap_or("");
    while cmd.contains('=') && !cmd.starts_with('-') {
        cmd = tokens.next().unwrap_or("");
    }
    let base = std::path::Path::new(cmd)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| cmd.to_string());
    let args: Vec<&str> = tokens.collect();
    let first_arg = args
        .iter()
        .copied()
        .find(|a| !a.starts_with('-') && !a.starts_with('>'))
        .map(|a| a.trim_matches(|c| c == '"' || c == '\''))
        .filter(|a| !a.is_empty());
    let arg_name = |arg: &str| {
        std::path::Path::new(arg.trim_end_matches('/'))
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty() && n != "." && n != "~")
    };

    match base.as_str() {
        "ls" | "find" | "tree" | "fd" => match first_arg.and_then(arg_name) {
            Some(name) => tf("Listing {detail}", &[("detail", clip_step(&name, 24))]),
            None => t("Listing files").to_string(),
        },
        "rg" | "grep" | "ag" | "ack" => {
            let query = first_arg.map(|q| clip_step(q, 20));
            super::tool_line("Search", query.as_deref(), true, None).1
        }
        "cat" | "head" | "tail" | "bat" | "less" => {
            let file = first_arg.and_then(arg_name);
            super::tool_line("Read", file.as_deref(), true, None).1
        }
        "curl" | "wget" => t("Fetching web data").to_string(),
        "git" => t("Checking git status").to_string(),
        "du" | "df" | "stat" | "wc" => t("Checking file stats").to_string(),
        "pytest" => t("Running tests").to_string(),
        "cargo" | "npm" | "pnpm" | "yarn" | "go" => match first_arg {
            Some("test") => t("Running tests").to_string(),
            Some("build" | "check" | "clippy" | "run") => t("Building project").to_string(),
            _ => super::tool_line("Run", Some(&clip_step(&base, 24)), true, None).1,
        },
        "python" | "python3" | "node" | "ruby" | "osascript" | "sh" | "bash" | "zsh" => {
            t("Running script").to_string()
        }
        "" => super::tool_line("Run", None, true, None).1,
        other => {
            let label = match first_arg.and_then(arg_name) {
                Some(target) => format!("{other} {target}"),
                None => other.to_string(),
            };
            super::tool_line("Run", Some(&clip_step(&label, 24)), true, None).1
        }
    }
}

fn clip_step(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((cut, _)) => format!("{}…", text[..cut].trim_end()),
        None => text.to_string(),
    }
}

/// Collect all visible assistant bubble segments emitted in chronological order
/// during a turn. Text separated by tool calls stays in separate bubbles so
/// pre-tool progress messages remain visible both while working and once done.
fn turn_bubbles(items: &[ChatItem]) -> Vec<String> {
    let mut bubbles = Vec::new();
    let mut chunk: Vec<&str> = Vec::new();
    let flush = |chunk: &mut Vec<&str>, bubbles: &mut Vec<String>| {
        if chunk.is_empty() {
            return;
        }
        let joined = chunk.join("\n\n");
        chunk.clear();
        let cleaned = super::without_control_lines_for_bubbles(&joined);
        if cleaned.trim().is_empty() || bots::is_pass(&cleaned) {
            return;
        }
        bubbles.extend(bots::split_bubbles(&cleaned));
    };
    for item in items {
        match item {
            ChatItem::Assistant(text) if crate::threads::provider_error(text).is_none() => {
                if !text.trim().is_empty() {
                    chunk.push(text.as_str());
                }
            }
            ChatItem::Tool { .. } | ChatItem::Approval { .. } | ChatItem::Question { .. } => {
                flush(&mut chunk, &mut bubbles);
            }
            _ => {}
        }
    }
    flush(&mut chunk, &mut bubbles);
    bubbles
}

fn prepare_reply_bubbles(
    bubbles: &mut Vec<String>,
    workspace: Option<&Path>,
    remote: bool,
    scope: super::TurnGenerationScope,
    images: &mut Vec<PathBuf>,
    files: &mut Vec<PathBuf>,
) {
    use markdown::{ParseOptions, mdast::Node, to_mdast};

    fn add_image_preview(
        url: &str,
        workspace: Option<&Path>,
        remote: bool,
        scope: super::TurnGenerationScope,
        images: &mut Vec<PathBuf>,
    ) -> bool {
        if remote {
            let Some(resolved) = crate::style::resolve_file_link(url, workspace, true) else {
                return false;
            };
            if super::contains_file_path(images, &resolved.path, true) {
                return true;
            }
            if super::is_image_path(&resolved.path) && super::is_thread_produced_file(&resolved.path, true) {
                images.push(resolved.path);
                return true;
            }
            return false;
        }
        let Some(path) = crate::style::local_path(url, workspace)
            .filter(|path| super::is_image_path(path) && path.is_file() && super::cached_image_dimensions(path).is_some())
        else {
            return false;
        };
        if super::contains_file_path(images, &path, false) {
            return true;
        }
        if !scope.produced_local_file(&path) && !super::is_thread_produced_file(&path, false) {
            return false;
        }
        images.push(path);
        true
    }

    fn add_file_card(
        url: &str,
        workspace: Option<&Path>,
        remote: bool,
        scope: super::TurnGenerationScope,
        files: &mut Vec<PathBuf>,
    ) {
        if remote {
            return;
        }
        if let Some(resolved) = crate::style::resolve_file_link(url, workspace, false)
            && !resolved.has_line_anchor
            && !super::is_image_path(&resolved.path)
            && super::is_deliverable_extension(&resolved.path)
            && (scope.produced_local_file(&resolved.path) || super::is_thread_produced_file(&resolved.path, false))
        {
            super::push_unique_file(files, resolved.path, false);
        }
    }

    fn inspect(
        node: &Node,
        workspace: Option<&Path>,
        remote: bool,
        scope: super::TurnGenerationScope,
        images: &mut Vec<PathBuf>,
        files: &mut Vec<PathBuf>,
        edits: &mut Vec<(Range<usize>, String)>,
    ) -> bool {
        match node {
            Node::Image(image) => {
                let previewed = add_image_preview(&image.url, workspace, remote, scope, images);
                let local = image.url.starts_with("file://")
                    || crate::paths::is_any_absolute(Path::new(&image.url))
                    || url::Url::parse(&image.url).is_err();
                if (previewed || local) && let Some(position) = &image.position {
                    // Show images generated by this turn below the reply; turn
                    // existing workspace images into clickable links instead of
                    // dumping them as thumbnails, and keep alt text if missing.
                    let replacement = if previewed {
                        String::new()
                    } else if !remote
                        && let Some(existing) = crate::style::local_path(&image.url, workspace)
                            .filter(|p| p.is_file())
                    {
                        let label = if !image.alt.trim().is_empty() {
                            image.alt.trim().to_string()
                        } else {
                            existing
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| image.url.clone())
                        };
                        format!("[{label}]({})", image.url)
                    } else {
                        image.alt.trim().to_string()
                    };
                    let visible = !replacement.is_empty();
                    edits.push((position.start.offset..position.end.offset, replacement));
                    return visible;
                }
                true
            }
            Node::Text(text) => !text.value.trim().is_empty(),
            Node::Html(html) if html.value.trim().strip_prefix("<!--")
                .and_then(|comment| comment.split_once("-->"))
                .is_some_and(|(_, rest)| rest.trim().is_empty()) => false,
            Node::Break(_) | Node::Definition(_) | Node::FootnoteDefinition(_) => false,
            node => {
                if let Node::Link(link) = node {
                    if !add_image_preview(&link.url, workspace, remote, scope, images) {
                        add_file_card(&link.url, workspace, remote, scope, files);
                    }
                }
                let Some(children) = node.children() else { return true };
                let mut visible = false;
                for child in children {
                    visible |= inspect(child, workspace, remote, scope, images, files, edits);
                }
                visible
            }
        }
    }

    bubbles.retain_mut(|bubble| {
        if bubble.trim().is_empty() || bots::is_pass(bubble) {
            return false;
        }
        if !bubble.contains(['[', '<', '>', '&']) {
            return true;
        }
        let Ok(root) = to_mdast(bubble, &ParseOptions::gfm()) else { return true };
        let mut edits = Vec::new();
        if !inspect(&root, workspace, remote, scope, images, files, &mut edits) {
            return false;
        }
        for (range, replacement) in edits.into_iter().rev() {
            bubble.replace_range(range, &replacement);
        }
        !bubble.trim().is_empty()
    });
}

/// Tables and fenced code blocks rely on the parent bubble's width rather than
/// expanding a shrink-wrapped flex item; give those bubbles full max width so
/// table columns never collapse into a narrow strip.
fn needs_wide_bubble(segment: &str) -> bool {
    let mut saw_pipe_line = false;
    for line in segment.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            return true;
        }
        if trimmed.contains('|') {
            if saw_pipe_line && is_table_separator(trimmed) {
                return true;
            }
            saw_pipe_line = true;
        } else {
            saw_pipe_line = false;
        }
    }
    false
}

fn is_table_separator(trimmed: &str) -> bool {
    let inner = trimmed.trim_matches('|').trim();
    !inner.is_empty()
        && inner.contains('-')
        && inner
            .chars()
            .all(|c| c == '-' || c == ':' || c == '|' || c.is_whitespace())
}

fn render_markdown_bubble(
    id: impl Into<ElementId>,
    segment: &str,
    in_row: bool,
    machine: Option<String>,
    workspace: Option<&Path>,
    panel: WeakEntity<AgentPanel>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let wide = needs_wide_bubble(segment);
    let md = super::bind_markdown_links(
        crate::style::markdown(id, segment.to_string(), cx).selectable(true),
        panel,
        machine,
        workspace.map(Path::to_path_buf),
    );
    div()
        .map(|this| {
            if wide {
                if in_row {
                    this.flex_1().min_w_0().max_w(relative(0.84))
                } else {
                    this.w_full().min_w_0().max_w(relative(0.84))
                }
            } else {
                this.max_w(relative(0.80))
            }
        })
        .px(px(14.))
        .py(px(10.))
        .rounded(px(16.))
        .bg(theme.secondary)
        .text_size(TEXT)
        .line_height(relative(1.6))
        .child(if wide {
            div().w_full().min_w_0().child(md).into_any_element()
        } else {
            md.into_any_element()
        })
}

/// Flatten Markdown into a single-line plain-text snippet for sidebar previews.
fn markdown_preview_text(text: &str) -> String {
    use markdown::{ParseOptions, mdast::Node, to_mdast};
    use std::sync::LazyLock;

    fn preview_slice(text: &str) -> &str {
        const SOFT_LIMIT: usize = 512;
        const HARD_LIMIT: usize = 1024;
        for (ix, (byte, ch)) in text.char_indices().enumerate() {
            if ix >= SOFT_LIMIT && ch == '\n' {
                return &text[..byte];
            }
            if ix == HARD_LIMIT {
                return &text[..byte];
            }
        }
        text
    }

    fn push_space(out: &mut String) {
        if !out.is_empty() && !out.ends_with(char::is_whitespace) {
            out.push(' ');
        }
    }

    fn strip_unparsed_inline_markers(text: &str) -> String {
        static STRONG: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"\*\*([^\s*\r\n](?:[^*\r\n]*[^\s*\r\n])?)\*\*").unwrap()
        });
        static STRIKE: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"~~([^\s~\r\n](?:[^~\r\n]*[^\s~\r\n])?)~~").unwrap()
        });
        let s = STRONG.replace_all(text, "$1");
        STRIKE.replace_all(&s, "$1").into_owned()
    }

    fn strip_html_tags(html: &str) -> String {
        let mut out = String::with_capacity(html.len());
        let mut in_tag = false;
        for ch in html.chars() {
            match ch {
                '<' => {
                    in_tag = true;
                    push_space(&mut out);
                }
                '>' if in_tag => in_tag = false,
                _ if !in_tag => out.push(ch),
                _ => {}
            }
        }
        out
    }

    fn collect(node: &Node, out: &mut String) {
        match node {
            Node::Text(t) => out.push_str(&strip_unparsed_inline_markers(&t.value)),
            Node::InlineCode(c) => out.push_str(&c.value),
            Node::Code(c) => {
                push_space(out);
                out.push_str(&c.value);
                push_space(out);
            }
            Node::Image(img) => {
                let alt = img.alt.trim();
                if !alt.is_empty() {
                    out.push_str(alt);
                } else {
                    push_space(out);
                    out.push_str(&format!("[{}]", t("Image")));
                    push_space(out);
                }
            }
            Node::ImageReference(img) => {
                let alt = img.alt.trim();
                if !alt.is_empty() {
                    out.push_str(alt);
                } else {
                    push_space(out);
                    out.push_str(&format!("[{}]", t("Image")));
                    push_space(out);
                }
            }
            Node::Break(_) => push_space(out),
            Node::Html(h) => {
                let trimmed = h.value.trim_start();
                if trimmed.len() >= 3 && trimmed[..3].eq_ignore_ascii_case("<br") {
                    push_space(out);
                } else {
                    let stripped = strip_html_tags(&h.value);
                    let trimmed = stripped.trim();
                    if !trimmed.is_empty() {
                        push_space(out);
                        out.push_str(trimmed);
                        push_space(out);
                    }
                }
            }
            Node::ThematicBreak(_)
            | Node::Definition(_)
            | Node::FootnoteDefinition(_)
            | Node::FootnoteReference(_) => {}
            Node::List(list) => {
                let mut index = list.start.unwrap_or(1);
                for item in &list.children {
                    let mut item_text = String::new();
                    collect(item, &mut item_text);
                    let item_text = item_text.trim();
                    if !item_text.is_empty() {
                        push_space(out);
                        if list.ordered {
                            out.push_str(&format!("{index}. "));
                            index += 1;
                        }
                        out.push_str(item_text);
                        push_space(out);
                    }
                }
            }
            Node::Strong(_)
            | Node::Emphasis(_)
            | Node::Delete(_)
            | Node::Link(_)
            | Node::LinkReference(_) => {
                if let Some(children) = node.children() {
                    for child in children {
                        collect(child, out);
                    }
                }
            }
            _ => {
                if let Some(children) = node.children() {
                    for child in children {
                        let is_block = !matches!(
                            child,
                            Node::Text(_)
                                | Node::InlineCode(_)
                                | Node::Strong(_)
                                | Node::Emphasis(_)
                                | Node::Delete(_)
                                | Node::Link(_)
                                | Node::LinkReference(_)
                                | Node::Image(_)
                                | Node::ImageReference(_)
                                | Node::Break(_)
                                | Node::Html(_)
                                | Node::FootnoteReference(_)
                        );
                        if is_block {
                            push_space(out);
                        }
                        collect(child, out);
                        if is_block {
                            push_space(out);
                        }
                    }
                }
            }
        }
    }

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let slice = preview_slice(trimmed);
    {
        use std::collections::HashMap;
        use std::sync::{Mutex, OnceLock};
        static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(guard) = cache.lock()
            && let Some(hit) = guard.get(slice)
        {
            return hit.clone();
        }
        let normalized = crate::style::normalize_markdown_bold(slice);
        let plain = match to_mdast(&normalized, &ParseOptions::gfm()) {
            Ok(root) => {
                let mut out = String::with_capacity(normalized.len());
                collect(&root, &mut out);
                out
            }
            Err(_) => strip_unparsed_inline_markers(&normalized),
        };
        let result = plain.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Ok(mut guard) = cache.lock() {
            if guard.len() > 256 {
                guard.clear();
            }
            guard.insert(slice.to_string(), result.clone());
        }
        result
    }
}

/// One-line snippet of the latest visible message in a bot or group chat.
fn last_chat_preview(chat: &bots::Chat, members: &[Bot], is_group: bool) -> Option<String> {
    for message in chat.messages.iter().rev() {
        if message.work_only() {
            continue;
        }
        let collapsed = if message.error {
            super::display_error(&message.text)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            markdown_preview_text(&super::without_control_lines(&message.text))
        };
        let body = if !collapsed.is_empty() {
            collapsed
        } else if !message.images.is_empty() {
            format!("[{}]", t("Image"))
        } else {
            continue;
        };
        let line = if is_group {
            if let Some(name) = message
                .from
                .as_deref()
                .and_then(|id| members.iter().find(|b| b.id == id))
                .map(|b| b.name.as_str())
            {
                format!("{name}: {body}")
            } else {
                body
            }
        } else {
            body
        };
        return Some(line.chars().take(120).collect());
    }
    None
}

/// A group's face: its first bots' faces, overlapping.
fn stacked_avatars<'a>(members: impl Iterator<Item = &'a Bot>, size: Pixels, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let shown: Vec<&Bot> = members.take(3).collect();
    if shown.is_empty() {
        return bots::avatar("👥", "group", size, cx).into_any_element();
    }
    let small = if shown.len() == 1 { size } else { size * 0.72 };
    let step = if shown.len() == 1 { px(0.) } else { (size - small) / (shown.len() - 1) as f32 };
    div()
        .relative()
        .flex_none()
        .size(size)
        .children(shown.iter().enumerate().map(|(n, bot)| {
            div()
                .absolute()
                .left(step * n as f32)
                .top(if n % 2 == 0 { px(0.) } else { size - small })
                .rounded_full()
                .bg(theme.background)
                .border_1()
                .border_color(theme.background)
                .child(bots::avatar(&bot.avatar, &bot.id, small - px(2.), cx))
        }))
        .into_any_element()
}

fn bot_menu(
    panel: WeakEntity<AgentPanel>,
    id: String,
    is_cloud: bool,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, _| {
        let (open, edit, im_panel, delete) = (panel.clone(), panel.clone(), panel.clone(), panel.clone());
        let (a, c, im_id, d) = (id.clone(), id.clone(), id.clone(), id.clone());
        let menu = menu.item(crate::style::menu_item_with_icon(t("Open chat"), IconName::MessageCircle).on_click(move |_, window, cx| {
            open.update(cx, |this, cx| this.open_bot(&a, window, cx)).ok();
        }));
        let menu = if is_cloud {
            menu
        } else {
            menu.item(crate::style::menu_item_with_icon(t("Edit bot…"), IconName::Pencil).on_click(move |_, window, cx| {
                edit.update(cx, |this, cx| this.open_bot_dialog(Some(c.clone()), window, cx)).ok();
            }))
        };
        menu.item(crate::style::menu_item_with_icon(t("IM Channels…"), IconName::Send).on_click(move |_, window, cx| {
            im_panel
                .update(cx, |this, cx| this.open_im_channels_for_bot(im_id.clone(), window, cx))
                .ok();
        }))
        .separator()
            .item(crate::style::menu_item_with_icon(t("Delete…"), IconName::Trash).on_click(move |_, window, cx| {
                delete.update(cx, |this, cx| this.confirm_delete_bot(d.clone(), window, cx)).ok();
            }))
    }
}

fn group_menu(panel: WeakEntity<AgentPanel>, id: u64) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, _| {
        let (edit, im_panel, delete) = (panel.clone(), panel.clone(), panel.clone());
        menu.item(crate::style::menu_item_with_icon(t("Edit group chat…"), IconName::UserPlus).on_click(move |_, window, cx| {
            edit.update(cx, |this, cx| this.open_group_dialog(Some(id), window, cx)).ok();
        }))
        .item(crate::style::menu_item_with_icon(t("IM Channels…"), IconName::Send).on_click(move |_, window, cx| {
            im_panel
                .update(cx, |this, cx| this.open_im_channels_for_group(id, window, cx))
                .ok();
        }))
        .separator()
        .item(crate::style::menu_item_with_icon(t("Delete…"), IconName::Trash).on_click(move |_, window, cx| {
            delete.update(cx, |this, cx| this.confirm_delete(id, window, cx)).ok();
        }))
    }
}

fn chat_divider_label(is_new_topic: bool, is_task_run: bool, at: u64) -> Option<String> {
    let time = (at > 0).then(|| clock_time(at)).filter(|s| !s.is_empty());
    if is_new_topic {
        Some(match time {
            Some(time) => format!("{} · {time}", t("New topic")),
            None => t("New topic").to_string(),
        })
    } else if is_task_run {
        time
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{
        chat_divider_label, clock_time, last_chat_preview, live_bot_step_label, markdown_preview_text, mention_query,
        needs_wide_bubble, prepare_reply_bubbles, t, turn_bubbles,
    };
    use crate::bots::{self, GroupMessage};
    use crate::threads::{ChatItem, ToolStatus};

    #[test]
    fn the_mention_being_typed_is_found() {
        let at_end = |text: &str| mention_query(text, text.len()).map(|(range, query)| (range, query.to_string()));
        assert_eq!(at_end("hi @Co"), Some((3..6, "Co".into())));
        assert_eq!(at_end("@"), Some((0..1, String::new())));
        assert_eq!(at_end("mail a@b"), None);
        assert_eq!(at_end("@Code done"), None);
        assert_eq!(at_end("nothing"), None);

        let prefix = "你好，＠阿";
        let draft = format!("{prefix} 明天见");
        assert_eq!(mention_query(&draft, prefix.len()), Some(("你好，".len()..prefix.len(), "阿")));
        assert_eq!(mention_query(&draft, 1), None);
    }

    #[test]
    fn bot_replies_preview_local_images_once_without_an_empty_bubble() {
        let workspace = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&workspace).unwrap();
        let path = workspace.join("cute kitten.png");
        image::RgbImage::new(4, 3).save(&path).unwrap();
        let doc = workspace.join("outline.md");
        std::fs::write(&doc, "# Outline\n").unwrap();
        let code = workspace.join("computer.rs");
        std::fs::write(&code, "fn main() {}\n").unwrap();
        let doc_url = url::Url::from_file_path(&doc).unwrap();
        let code_url = url::Url::from_file_path(&code).unwrap();
        let file_url = url::Url::from_file_path(&path).unwrap();
        let mut bubbles = vec![
            "   ".into(),
            "<!-- hidden -->".into(),
            "Here it is.".into(),
            "![Kitten](cute%20kitten.png)".into(),
            format!("Saved as [cute kitten.png]({file_url}), [outline.md]({doc_url}), and [computer.rs]({code_url})."),
            format!("Line ref [outline.md:1]({doc_url}#L1)."),
            "![Missing preview](missing.png)".into(),
            "![](missing.png)".into(),
            "`![code](cute%20kitten.png)`".into(),
        ];
        let mut images = Vec::new();
        let mut files = Vec::new();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let generated_scope = super::super::TurnGenerationScope {
            has_mutating_tool: true,
            window: Some((now.saturating_sub(10), now + 10)),
        };
        prepare_reply_bubbles(&mut bubbles, Some(&workspace), false, generated_scope, &mut images, &mut files);
        assert_eq!(images, [path.clone()]);
        assert_eq!(files, [doc.clone()]);
        assert_eq!(bubbles, [
            "Here it is.".to_string(),
            format!("Saved as [cute kitten.png]({file_url}), [outline.md]({doc_url}), and [computer.rs]({code_url})."),
            format!("Line ref [outline.md:1]({doc_url}#L1)."),
            "Missing preview".into(),
            "`![code](cute%20kitten.png)`".into(),
        ]);

        // Read-only turn (or files outside this turn's window) must NOT turn
        // existing workspace images or files into cards/thumbnails.
        let mut readonly_bubbles = vec![
            format!("[outline.md]({doc_url}) explains the project."),
            format!("Also see [cute kitten.png]({file_url})."),
            "![Kitten](cute%20kitten.png)".into(),
        ];
        let mut readonly_images = Vec::new();
        let mut readonly_files = Vec::new();
        let readonly_scope = super::super::TurnGenerationScope::default();
        prepare_reply_bubbles(
            &mut readonly_bubbles,
            Some(&workspace),
            false,
            readonly_scope,
            &mut readonly_images,
            &mut readonly_files,
        );
        std::fs::remove_dir_all(&workspace).unwrap();
        assert!(readonly_images.is_empty());
        assert!(readonly_files.is_empty());
        assert_eq!(readonly_bubbles, [
            format!("[outline.md]({doc_url}) explains the project."),
            format!("Also see [cute kitten.png]({file_url})."),
            "[Kitten](cute%20kitten.png)".to_string(),
        ]);
    }

    #[test]
    fn tables_and_code_blocks_request_wide_bubbles() {
        assert!(needs_wide_bubble("其余文件按类型看：\n\n| 类型 | 总数 |\n| --- | --- |\n| 图片 | 24 |"));
        assert!(needs_wide_bubble("示例：\n\n```rust\nfn main() {}\n```"));
        assert!(!needs_wide_bubble("普通一段聊天回复。"));
    }

    #[test]
    fn turn_bubbles_keeps_pre_tool_messages_as_separate_bubbles() {
        let tool = ChatItem::Tool {
            id: "1".into(),
            title: "Run".into(),
            detail: None,
            path: None,
            output: None,
            status: ToolStatus::Done,
            code: None,
            images: Vec::new(),
        };
        let items = vec![
            ChatItem::Assistant("先去查一下。".into()),
            tool,
            ChatItem::Assistant("查到了，共 3 个文件。".into()),
        ];
        assert_eq!(turn_bubbles(&items), vec!["先去查一下。", "查到了，共 3 个文件。"]);
    }

    #[test]
    fn live_step_label_tracks_running_tools_thinking_and_transitions() {
        let running_ls = ChatItem::Tool {
            id: "1".into(),
            title: "Run".into(),
            detail: Some("ls -la ~/Downloads".into()),
            path: None,
            output: None,
            status: ToolStatus::Running,
            code: None,
            images: Vec::new(),
        };
        assert!(live_bot_step_label(&[running_ls]).contains("Downloads"));

        let done_ls = ChatItem::Tool {
            id: "1".into(),
            title: "Run".into(),
            detail: Some("ls -la ~/Downloads".into()),
            path: None,
            output: Some("a.dmg".into()),
            status: ToolStatus::Done,
            code: None,
            images: Vec::new(),
        };
        // Once the tool finishes, it transitions away from the stale tool label.
        assert!(!live_bot_step_label(&[done_ls.clone()]).contains("Downloads"));
        assert_eq!(
            live_bot_step_label(&[done_ls.clone(), ChatItem::Thinking("**Grouping download files**".into())]),
            "Grouping download files"
        );
        assert_ne!(
            live_bot_step_label(&[done_ls, ChatItem::Assistant("整理好了".into())]),
            "Grouping download files"
        );
    }

    #[test]
    fn markdown_preview_text_strips_markdown_syntax_to_plain_text() {
        assert_eq!(
            markdown_preview_text("**这台 Mac 上，当前的慢**主要来自后台任务。"),
            "这台 Mac 上，当前的慢主要来自后台任务。"
        );
        assert_eq!(
            markdown_preview_text("**这台 Mac 上，当前的慢：**主要来自后台任务。"),
            "这台 Mac 上，当前的慢： 主要来自后台任务。"
        );
        assert_eq!(
            markdown_preview_text("**这台 Mac 上，当前的慢。**主要来自后台任务。"),
            "这台 Mac 上，当前的慢。 主要来自后台任务。"
        );
        assert_eq!(
            markdown_preview_text("### 排查结论\n\n- 查看 [日志](https://example.com) 和 `Cargo.toml`\n- ~~旧方案~~ *新方案*"),
            "排查结论 查看 日志 和 Cargo.toml 旧方案 新方案"
        );
        assert_eq!(
            markdown_preview_text("1. 清理缓存\n2. 重启服务"),
            "1. 清理缓存 2. 重启服务"
        );
        assert_eq!(
            markdown_preview_text("| 类型 | 数量 |\n| --- | --- |\n| 图片 | 24 |"),
            "类型 数量 图片 24"
        );
        assert_eq!(
            markdown_preview_text("```rust\nfn main() {}\n```"),
            "fn main() {}"
        );
        assert_eq!(
            markdown_preview_text("保留 `**code**` 与 foo_bar 和 2 ** 3"),
            "保留 **code** 与 foo_bar 和 2 ** 3"
        );
    }

    #[test]
    fn last_chat_preview_renders_clean_plain_text() {
        let mut chat = bots::Chat::default();
        chat.messages.push(GroupMessage::bot(
            "bot_1",
            "**这台 Mac 上，当前的慢**是因为索引还没跑完。\n<bubble/>\n详情看 [报告](https://example.com)。".into(),
            false,
        ));
        assert_eq!(
            last_chat_preview(&chat, &[], false).as_deref(),
            Some("这台 Mac 上，当前的慢是因为索引还没跑完。 详情看 报告。")
        );
    }

    #[test]
    fn bot_replies_preview_fastclaw_thread_files_and_remote_images_cleanly() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let files_dir = root.join(".codeany").join("threads").join("987654").join("files");
        std::fs::create_dir_all(&files_dir).unwrap();
        let shot = files_dir.join("1765033600_idoubi.png");
        image::RgbImage::new(8, 6).save(&shot).unwrap();

        // Even with no workspace and a default (no-mutating-tool) scope, images
        // downloaded into a thread's `files/` directory preview cleanly without
        // leaving stray alt-text bubbles behind.
        let mut bubbles = vec![
            "搞定 👇".to_string(),
            format!("![idoubi.ai 截图]({})", shot.display()),
            format!("![idoubi.png]({})", shot.display()),
        ];
        let mut images = Vec::new();
        let mut files = Vec::new();
        prepare_reply_bubbles(
            &mut bubbles,
            None,
            false,
            super::super::TurnGenerationScope::default(),
            &mut images,
            &mut files,
        );
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(images, vec![shot]);
        assert_eq!(bubbles, vec!["搞定 👇".to_string()]);

        // On a remote device, markdown images whose target is already in `images`
        // (or lives in `.codeany/threads/<id>/files/`) are collected & stripped
        // cleanly instead of collapsing into plain alt text.
        let remote_shot = std::path::PathBuf::from("/home/dev/.codeany/threads/42/files/1_idoubi.jpg");
        let mut remote_bubbles = vec![
            "再试一次：".to_string(),
            format!("![idoubi.ai 首页]({})", remote_shot.display()),
        ];
        let mut remote_images = Vec::new();
        let mut remote_files = Vec::new();
        prepare_reply_bubbles(
            &mut remote_bubbles,
            None,
            true,
            super::super::TurnGenerationScope::default(),
            &mut remote_images,
            &mut remote_files,
        );
        assert_eq!(remote_images, vec![remote_shot]);
        assert_eq!(remote_bubbles, vec!["再试一次：".to_string()]);
    }

    #[test]
    fn chat_divider_label_includes_time_for_new_topics_and_task_runs() {
        let ts = 1_765_026_000;
        let expected_time = clock_time(ts);
        assert!(!expected_time.is_empty());
        assert_eq!(
            chat_divider_label(true, true, ts),
            Some(format!("{} · {expected_time}", t("New topic")))
        );
        assert_eq!(
            chat_divider_label(true, false, ts),
            Some(format!("{} · {expected_time}", t("New topic")))
        );
        assert_eq!(chat_divider_label(false, true, ts), Some(expected_time));
        assert_eq!(chat_divider_label(false, false, ts), None);
        assert_eq!(chat_divider_label(true, false, 0), Some(t("New topic").to_string()));
        assert_eq!(chat_divider_label(false, true, 0), None);
    }
}
