//! Bots in the agent panel: the Bots section of the sidebar, the dialogs
//! that make bots and group chats, and the bot/group chat view.

use gpui_kit::assets::IconName;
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
                if let Some(ix) = self.s().store.favorites.iter().position(|f| *f == key) {
                    self.sm().store.favorites.remove(ix);
                } else {
                    self.sm().store.favorites.push(key);
                }
                let favorites = self.s().store.favorites.clone();
                self.picker.update(cx, |picker, cx| picker.set_favorites(favorites.clone(), cx));
                if let Some((dialog, _)) = &self.bot_dialog {
                    dialog.update(cx, |dialog, cx| dialog.set_favorites(favorites, cx));
                }
                self.s().store.save();
                cx.notify();
                return;
            }
            BotDialogEvent::OpenAgentSettings => {
                window.close_dialog(cx);
                self.bot_dialog = None;
                cx.emit(super::AgentPanelEvent::OpenAgentSettings);
                cx.notify();
                return;
            }
            BotDialogEvent::SignIn(command) => {
                window.close_dialog(cx);
                self.bot_dialog = None;
                cx.emit(super::AgentPanelEvent::RunInTerminal(command.clone()));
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
        let all = self.workspace_bots();
        let group = id.and_then(|id| {
            let s = self.s();
            s.thread(id).and_then(|t| s.store.group_of(t)).cloned()
        });
        let editing = group.is_some();
        let dialog = cx.new(|cx| GroupDialog::new(all, group, window, cx));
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

    /// Whether the workspace shown supports bots: this device's workspaces,
    /// or another device's workspace whose CodeAny mirrors its own bots.
    pub(crate) fn workspace_has_bots(&self) -> bool {
        let s = self.s();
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

    /// The Bots tab of the sidebar.
    pub(crate) fn render_bots_section(&self, list: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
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
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Bots")),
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
        let shown = self.active.and_then(|id| s.thread(id)).map(|t| t.member_of.unwrap_or(t.id));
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
                    stacked_avatars(members, px(36.), cx),
                    title.clone(),
                    preview.clone(),
                    shown == Some(*id),
                    !self.hub.read(cx).group_busy(*id).is_empty(),
                    s.unread.contains(id),
                ),
            };
        drop(s);
        let menu: Box<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu> = match &entry {
            BotEntry::Bot(bot, _, _, _) => Box::new(bot_menu(panel.clone(), bot.id.clone())),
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
                            .truncate()
                            .text_size(TEXT)
                            .font_weight(if unread { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                            .text_color(theme.foreground)
                            .child(display_title(&title)),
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

    /// A group chat: its members, what was said, who is answering, and the composer.
    pub(crate) fn render_group_chat(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(thread) = self.s().thread(id).cloned() else { return div().into_any_element() };
        let Some(group) = thread.group.as_ref() else { return div().into_any_element() };
        let members: Vec<Bot> = {
            let s = self.s();
            group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect()
        };
        let busy = self.hub.read(cx).group_busy(id);

        // Keep to the newest message or live streaming bubble, unless scrolled up.
        let live_progress: usize = {
            let s = self.s();
            busy.iter()
                .filter_map(|b| s.bot_active_turn(id, b))
                .filter_map(|(member_id, range)| s.thread(member_id)?.items.get(range))
                .map(|slice| {
                    slice.len() * 1024
                        + slice
                            .iter()
                            .map(|item| match item {
                                ChatItem::Assistant(text) => text.len(),
                                ChatItem::Tool { title, .. } => title.len(),
                                _ => 0,
                            })
                            .sum::<usize>()
                })
                .sum()
        };
        let shape = (id, group.messages.len(), busy.len().wrapping_mul(1_000_003).wrapping_add(live_progress));
        if self.group_shown != Some(shape) {
            if self.group_shown.is_none_or(|(shown, _, _)| shown != id) {
                self.group_follow = true;
            }
            self.group_shown = Some(shape);
            if self.group_follow {
                // Applied at the next layout, with the new message in it.
                self.group_scroll.scroll_to_bottom();
            }
        }

        let is_group = thread.is_group_chat();
        let private_bot = (!is_group).then(|| members.first()).flatten();
        let (user_bg, user_fg) = user_bubble_palette(private_bot, theme.is_dark());

        let group_header = is_group.then(|| {
            div()
                .flex_none()
                .w_full()
                .h(px(44.))
                .px(layout::SPACE_6)
                .flex()
                .items_center()
                .gap(layout::SPACE_2)
                .border_b_1()
                .border_color(theme.border)
                .child(stacked_avatars(&members, px(24.), cx))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(TEXT)
                        .font_weight(FontWeight::MEDIUM)
                        .child(display_title(&thread.title)),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(tf("{n} bots", &[("n", members.len().to_string())])),
                )
                .child(div().flex_1())
                .child(
                    crate::style::chrome_button("edit-group")
                        .child(Icon::new(IconName::UserPlus).size(ICON))
                        .text_color(theme.muted_foreground)
                        .on_click(cx.listener(move |this, _, window, cx| this.open_group_dialog(Some(id), window, cx)))
                        .app_tooltip(t("Edit group chat")),
                )
        });

        let mut messages = div()
            .w_full()
            .max_w(layout::CONTENT_MAX)
            .mx_auto()
            .px(layout::SPACE_6)
            .py(layout::SPACE_6)
            .flex()
            .flex_col();
        if group.messages.is_empty() && is_group {
            let description = self.s().store.group_of(&thread).map(|g| g.description.clone()).unwrap_or_default();
            messages = messages.child(self.render_group_intro(&thread.title, &description, &members, cx));
        }
        let mut previous: Option<&GroupMessage> = None;
        for (ix, message) in group.messages.iter().enumerate() {
            // Where a private chat's next topic starts, with a fresh context.
            if ix > 0 && group.topics.iter().skip(1).any(|topic| topic.from == ix) {
                messages = messages.child(
                    div()
                        .mt(px(22.))
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_3)
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(div().flex_1().h(px(1.)).bg(theme.border))
                        .child(t("New topic"))
                        .child(div().flex_1().h(px(1.)).bg(theme.border)),
                );
                previous = None;
            }
            let follows = previous.is_some_and(|p| p.from == message.from && message.at.saturating_sub(p.at) < 300);
            let gap = if follows { px(8.) } else { px(18.) };
            let element = match &message.from {
                None => self.render_bot_user_message(id, ix, message, user_bg, user_fg, cx),
                Some(bot) => self.render_bot_message(
                    id,
                    ix,
                    message,
                    members.iter().find(|b| &b.id == bot),
                    is_group && !follows,
                    cx,
                ),
            };
            messages = messages.child(div().when(ix > 0, |this| this.mt(gap)).child(element));
            previous = Some(message);
        }
        for bot in busy.iter().filter_map(|b| members.iter().find(|m| &m.id == b)) {
            messages = messages.child(self.render_bot_working(id, bot, is_group, cx));
        }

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
                            this.group_scroll.scroll_to_bottom();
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
            .children(group_header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div()
                            .id("group-messages")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.group_scroll)
                            .on_scroll(cx.listener(|this, _, _, cx| {
                                // Reading back stops following; reaching the end resumes it.
                                let offset = this.group_scroll.offset().y;
                                let max = this.group_scroll.max_offset().y;
                                let follow = -offset >= max - px(24.);
                                if follow != this.group_follow {
                                    this.group_follow = follow;
                                    cx.notify();
                                }
                            }))
                            .child(messages),
                    )
                    .children(scroll_to_bottom),
            )
            .child(
                div()
                    .w_full()
                    .max_w(layout::CONTENT_MAX)
                    .mx_auto()
                    .px(layout::SPACE_6)
                    .pb(layout::SPACE_4)
                    .pt(layout::SPACE_2)
                    .flex_none()
                    .child(self.render_composer(Some(&thread), window, cx)),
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
            .child(stacked_avatars(members, px(48.), cx))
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

    /// Live in-progress state for a bot: streams any emitted assistant content
    /// immediately as bubbles, and keeps `[avatar] + shimmer step` directly
    /// beneath the latest bubble until the turn completes.
    fn render_bot_working(
        &self,
        chat_id: u64,
        bot: &Bot,
        is_group: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let state = self.s();
        let active = state
            .bot_active_turn(chat_id, &bot.id)
            .and_then(|(member_id, range)| state.thread(member_id).map(|member| (member, range)));

        let mut step_label = t("Working…").to_string();
        let mut live_bubbles: Vec<String> = Vec::new();
        let mut approvals: Vec<AnyElement> = Vec::new();

        if let Some((member, range)) = active
            && let Some(slice) = member.items.get(range.clone())
        {
            for (offset, item) in slice.iter().enumerate() {
                if matches!(item, ChatItem::Approval { decision: None, .. }) {
                    approvals.push(self.render_item(member.id, range.start + offset, item, false, cx));
                }
            }
            live_bubbles = turn_bubbles(slice);
            step_label = live_bot_step_label(slice);
        }
        drop(state);

        div()
            .id(SharedString::from(format!("group-active-{}", bot.id)))
            .mt(px(14.))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(8.))
            .when(is_group && !live_bubbles.is_empty(), |this| {
                this.child(bot_sender_header(Some(bot), cx))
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
                                cx,
                            )
                        })),
                )
            })
            .child(
                div()
                    .max_w(relative(0.84))
                    .py(px(2.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(bots::working_avatar(
                        &bot.avatar,
                        &bot.id,
                        px(24.),
                        SharedString::from(format!("working-avatar-{}", bot.id)),
                        cx,
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(
                                ShimmerText::new(step_label)
                                    .id(SharedString::from(format!("typing-{}", bot.id))),
                            ),
                    ),
            )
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
        let images = message.images.clone();
        let task = message.task.clone();
        let row_group = SharedString::from(format!("bot-user-row-{ix}"));

        let hover_actions = (!text.is_empty() || !images.is_empty()).then(|| {
            let resend_text = text.clone();
            let resend_images = images.clone();
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(2.))
                .invisible()
                .group_hover(row_group.clone(), |this| this.visible())
                .when(!text.is_empty(), |this| {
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
                            this.attachments.clone_from(&resend_images);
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
                this.child(super::render_message_attachments(
                    "bot-user-image",
                    ix,
                    &images,
                    true,
                    (360., 260.),
                    &theme,
                ))
            })
            .when(!text.is_empty(), |this| {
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

    fn render_bot_message(
        &self,
        chat_id: u64,
        ix: usize,
        message: &GroupMessage,
        bot: Option<&Bot>,
        show_sender: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let panel = cx.entity().downgrade();
        let state = self.s();
        let is_group_chat = state.thread(chat_id).is_some_and(Thread::is_group_chat);
        let bot_id_for_err = bot.map(|b| b.id.clone());
        let source = state.bot_reply_turn(chat_id, message).and_then(|(id, range)| {
            state.thread(id).map(|member| (member, range))
        });
        let (tool_images, duration_ms) = source
            .as_ref()
            .and_then(|(member, range)| member.items.get(range.clone()))
            .map(|slice| {
                let mut imgs = Vec::new();
                let mut ms = None;
                for item in slice {
                    match item {
                        ChatItem::Tool { title, images, .. } => {
                            if title == "Generate image" {
                                imgs.extend(super::generated_images(item));
                            } else {
                                imgs.extend(images.iter().cloned());
                            }
                        }
                        ChatItem::TurnEnd { ms: turn_ms, .. } => ms = *turn_ms,
                        _ => {}
                    }
                }
                (imgs, ms)
            })
            .unwrap_or_default();

        let is_error = message.error || crate::threads::provider_error(&message.text).is_some();
        let (bubbles, full_copy_text) = if is_error {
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
        let has_text = !bubbles.is_empty();
        // Only fall back to the full work fold when a private turn produced
        // neither reply text nor tool images, so tool-only turns never vanish.
        let fallback_work = (!has_text && tool_images.is_empty())
            .then(|| {
                source.as_ref().and_then(|(member, range)| {
                    self.render_member_work(member, range.clone(), false, cx)
                })
            })
            .flatten();
        drop(state);

        let total_bubbles = bubbles.len();
        let timestamp_label = clock_time(message.at);
        let meta_label = match duration_ms {
            Some(ms) if ms >= 1000 => format!("{} · {}", timestamp_label, super::worked_for(Some(ms))),
            _ => timestamp_label,
        };

        let image_strip = (!tool_images.is_empty()).then(|| {
            super::render_message_attachments(
                "bot-tool-image",
                ix,
                &tool_images,
                false,
                (360., 260.),
                &theme,
            )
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
                    let bubble: AnyElement = if is_error {
                        let show_switch = !is_group_chat || err_bot_id.is_some();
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
                                    .child(gpui_kit::base::SelectableText::new(("bot-err", ix * 64 + seg_ix), segment)),
                            )
                            .when(show_switch, |this| {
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
                    } else {
                        render_markdown_bubble(("bot-bubble", ix * 64 + seg_ix), &segment, true, cx)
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

        div()
            .id(("group-message", ix))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .items_start()
            .gap(px(6.))
            .when(show_sender, |this| this.child(bot_sender_header(bot, cx)))
            .children(image_strip)
            .when_some(fallback_work, |this, work| {
                this.child(div().w_full().max_w(relative(0.80)).min_w_0().child(work))
            })
            .children(bubble_stack)
            .into_any_element()
    }

    /// Above a group chat's composer: the bots to mention, those matching
    /// the `@` being typed first.
    pub(crate) fn render_mention_bar(&self, thread: &Thread, cx: &mut Context<Self>) -> Option<AnyElement> {
        let group = thread.group.as_ref().filter(|_| thread.is_group_chat())?;
        let theme = cx.theme().clone();
        let text = self.composer.read(cx).value().to_string();
        let query = mention_query(&text);
        let s = self.s();
        let mut members: Vec<Bot> = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
        drop(s);
        if let Some(query) = &query {
            let query = query.to_lowercase();
            members.retain(|b| b.name.to_lowercase().starts_with(&query) || b.name.to_lowercase().contains(&query));
        }
        if members.is_empty() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(layout::SPACE_1)
                .child(Icon::new(IconName::AtSign).size(ICON).text_color(theme.muted_foreground))
                .children(members.into_iter().map(|bot| {
                    let name = bot.name.clone();
                    div()
                        .id(SharedString::from(format!("mention-{}", bot.id)))
                        .h(px(26.))
                        .pl(px(3.))
                        .pr(layout::SPACE_2)
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .rounded_full()
                        .border_1()
                        .border_color(if query.is_some() { theme.primary.opacity(0.5) } else { theme.border })
                        .text_size(TEXT)
                        .cursor_pointer()
                        .hover(|this| this.bg(theme.list_hover))
                        .child(bots::avatar(&bot.avatar, &bot.id, px(20.), cx))
                        .child(bot.name.clone())
                        .on_click(cx.listener(move |this, _, window, cx| this.insert_mention(&name, window, cx)))
                })
                .collect::<Vec<_>>())
                .into_any_element(),
        )
    }

    fn insert_mention(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).value().to_string();
        let base = match mention_query(&text) {
            Some(query) => text[..text.len() - query.len() - 1].to_string(),
            None if text.is_empty() || text.ends_with(char::is_whitespace) => text,
            None => format!("{text} "),
        };
        let value = format!("{base}@{name} ");
        self.composer.update(cx, |composer, cx| {
            composer.set_value(value, window, cx);
            composer.focus(window, cx);
        });
        cx.notify();
    }
}

/// The name being typed after an `@` at the end of `text`, if one is.
fn mention_query(text: &str) -> Option<String> {
    let at = text.rfind('@')?;
    let before = text[..at].chars().last();
    if before.is_some_and(|c| !c.is_whitespace()) {
        return None;
    }
    let query = &text[at + 1..];
    (!query.contains(char::is_whitespace) && query.chars().count() <= 24).then(|| query.to_string())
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
    let theme = cx.theme();
    let (avatar, id, name) = bot.map_or(("❔", "removed", t("Removed bot")), |b| {
        (b.avatar.as_str(), b.id.as_str(), b.name.as_str())
    });
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(bots::avatar(avatar, id, px(20.), cx))
        .child(
            div()
                .text_size(rems(0.88))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(name.to_owned()),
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
            .and_then(|d| std::path::Path::new(d).file_name())
            .map(|name| name.to_string_lossy().into_owned()),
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
            ChatItem::Tool { .. } | ChatItem::Approval { .. } => {
                flush(&mut chunk, &mut bubbles);
            }
            _ => {}
        }
    }
    flush(&mut chunk, &mut bubbles);
    bubbles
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
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let wide = needs_wide_bubble(segment);
    let md = crate::style::markdown(id, super::normalize_message_bold(segment).into_owned(), cx)
        .selectable(true);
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
    let normalized = super::normalize_message_bold(slice);
    let plain = match to_mdast(&normalized, &ParseOptions::gfm()) {
        Ok(root) => {
            let mut out = String::with_capacity(normalized.len());
            collect(&root, &mut out);
            out
        }
        Err(_) => strip_unparsed_inline_markers(&normalized),
    };
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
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
fn stacked_avatars(members: &[Bot], size: Pixels, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let shown: Vec<&Bot> = members.iter().take(3).collect();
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

fn bot_menu(panel: WeakEntity<AgentPanel>, id: String) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, _| {
        let (open, edit, delete) = (panel.clone(), panel.clone(), panel.clone());
        let (a, c, d) = (id.clone(), id.clone(), id.clone());
        menu.item(crate::style::menu_item_with_icon(t("Open chat"), IconName::MessageCircle).on_click(move |_, window, cx| {
            open.update(cx, |this, cx| this.open_bot(&a, window, cx)).ok();
        }))
        .item(crate::style::menu_item_with_icon(t("Edit bot…"), IconName::Pencil).on_click(move |_, window, cx| {
            edit.update(cx, |this, cx| this.open_bot_dialog(Some(c.clone()), window, cx)).ok();
        }))
        .separator()
        .item(crate::style::menu_item_with_icon(t("Delete…"), IconName::Trash).on_click(move |_, window, cx| {
            delete.update(cx, |this, cx| this.confirm_delete_bot(d.clone(), window, cx)).ok();
        }))
    }
}

fn group_menu(panel: WeakEntity<AgentPanel>, id: u64) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, _| {
        let (edit, delete) = (panel.clone(), panel.clone());
        menu.item(crate::style::menu_item_with_icon(t("Edit group chat…"), IconName::UserPlus).on_click(move |_, window, cx| {
            edit.update(cx, |this, cx| this.open_group_dialog(Some(id), window, cx)).ok();
        }))
        .separator()
        .item(crate::style::menu_item_with_icon(t("Delete…"), IconName::Trash).on_click(move |_, window, cx| {
            delete.update(cx, |this, cx| this.confirm_delete(id, window, cx)).ok();
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{last_chat_preview, live_bot_step_label, markdown_preview_text, mention_query, needs_wide_bubble, turn_bubbles};
    use crate::bots::{self, GroupMessage};
    use crate::threads::{ChatItem, ToolStatus};

    #[test]
    fn the_mention_being_typed_is_found() {
        assert_eq!(mention_query("hi @Co").as_deref(), Some("Co"));
        assert_eq!(mention_query("@").as_deref(), Some(""));
        assert_eq!(mention_query("mail a@b"), None);
        assert_eq!(mention_query("@Code done"), None);
        assert_eq!(mention_query("nothing"), None);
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
            "这台 Mac 上，当前的慢。主要来自后台任务。"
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
}
