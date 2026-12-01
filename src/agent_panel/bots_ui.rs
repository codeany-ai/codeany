//! Bots in the agent panel: the Bots section of the sidebar, the dialogs
//! that make bots and group chats, a bot's private chat when empty, and
//! the group chat view.

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, WindowExt as _,
    button::ButtonVariants as _,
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
use crate::threads::{ChatItem, Thread, UserMessage, clock_time, display_title};

/// A row of the Bots section: a bot (and its conversations, the latest
/// first) or a group chat.
enum BotEntry {
    /// A bot, its chat (made when first opened), and when that was last
    /// updated: one chat per bot.
    Bot(Bot, Option<u64>, u64),
    Group(u64, String, Vec<Bot>, u64),
}

impl AgentPanel {
    // ---- Actions ------------------------------------------------------------

    /// The agents a bot can run on: this device's, turned on and installed
    /// (bots run here).
    fn bot_agents(&self) -> Vec<agl::protocol::AgentInfo> {
        let enabled = self.s().store.enabled_agents.clone();
        self.local_agents()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.available && enabled.contains(&a.id))
            .collect()
    }

    /// Make a bot, or edit bot `id`.
    pub(crate) fn open_bot_dialog(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let bot = id.and_then(|id| self.s().store.bot(&id).cloned());
        let editing = bot.is_some();
        let agents = self.bot_agents();
        let favorites = self.s().store.favorites.clone();
        // A new bot starts on what the composer runs on.
        let default = (self.agent.clone(), self.model.clone(), self.effort.clone());
        let access = self.access.clone();
        let memory = bot.as_ref().map(|b| bots::read_memory(&b.id));
        let dialog = cx.new(|cx| BotDialog::new(bot, agents, favorites, default, access, memory, window, cx));
        let subscription = cx.subscribe_in(&dialog, window, Self::on_bot_dialog);
        self.bot_dialog = Some((dialog.clone(), subscription));
        let content = dialog.clone();
        window.open_dialog(cx, move |popup, _, _| {
            popup
                .w(px(crate::bot_dialog::WIDTH))
                .centered()
                .title(t(if editing { "Edit bot" } else { "Create bot" }))
                .on_ok(|_, _, _| false)
                .child(content.clone())
        });
        window.defer(cx, move |window, cx| dialog.update(cx, |dialog, cx| dialog.focus(window, cx)));
    }

    fn on_bot_dialog(&mut self, dialog: &Entity<BotDialog>, event: &BotDialogEvent, window: &mut Window, cx: &mut Context<Self>) {
        // A model starred in its picker is starred for every picker; the dialog stays.
        if let BotDialogEvent::ToggleFavorite { agent, model } = event {
            let key = (agent.clone(), model.clone());
            {
                let mut s = self.sm();
                match s.store.favorites.iter().position(|f| *f == key) {
                    Some(ix) => {
                        s.store.favorites.remove(ix);
                    }
                    None => s.store.favorites.push(key),
                }
                s.store.save();
            }
            let favorites = self.s().store.favorites.clone();
            self.picker.update(cx, |picker, cx| picker.set_favorites(favorites.clone(), cx));
            dialog.update(cx, |dialog, cx| dialog.set_favorites(favorites, cx));
            return;
        }
        window.close_dialog(cx);
        self.bot_dialog = None;
        match event {
            BotDialogEvent::OpenAgentSettings => cx.emit(super::AgentPanelEvent::OpenAgentSettings),
            BotDialogEvent::SignIn(command) => cx.emit(super::AgentPanelEvent::RunInTerminal(command.clone())),
            _ => {}
        }
        if let BotDialogEvent::Save(bot, memory) = event {
            // The memory as edited, if it was.
            if let Some(memory) = memory
                && *memory != bots::read_memory(&bot.id)
            {
                bots::write_memory(&bot.id, memory);
            }
            let is_new = self.s().store.bot(&bot.id).is_none();
            let mut bot = bot.clone();
            // A new bot belongs to the workspace it was made in.
            if is_new {
                bot.workspace = self.workspace.clone();
            }
            let id = bot.id.clone();
            self.hub.update(cx, |hub, cx| hub.save_bot(bot, cx));
            self.bots_expanded = true;
            // A new bot opens its chat, to start talking.
            if is_new {
                self.open_bot(&id, window, cx);
            }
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
        window.close_dialog(cx);
        self.group_dialog = None;
        match event {
            GroupDialogEvent::Cancel => {}
            GroupDialogEvent::NewBot => self.open_bot_dialog(None, window, cx),
            GroupDialogEvent::Save(group) => {
                let (group, workspace) = (group.clone(), self.workspace.clone());
                let chat = self.hub.update(cx, |hub, cx| hub.save_group(group, workspace, cx));
                // A new group opens its chat.
                if id.is_none() {
                    self.bots_expanded = true;
                    self.select_thread(chat, window, cx);
                }
            }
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
            Some(t("Its chats are deleted too, and it leaves its group chats.")),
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
    pub(crate) fn send_to_group(&mut self, id: u64, message: UserMessage, cx: &mut Context<Self>) {
        self.hub.update(cx, |hub, cx| hub.send_to_group(id, message, cx));
        self.group_follow = true;
    }

    /// When the bot of the chat shown is changed in its composer (agent,
    /// model, effort, access), the bot keeps it for its next chats.
    pub(crate) fn sync_bot_with_chat(&mut self) {
        let Some(id) = self.active else { return };
        let mut s = self.sm();
        let Some((bot, agent, model, effort, access)) = s
            .thread(id)
            .filter(|t| t.is_bot_chat())
            .map(|t| (t.bot.clone().unwrap_or_default(), t.agent.clone(), t.model.clone(), t.effort.clone(), t.access.clone()))
        else {
            return;
        };
        if let Some(bot) = s.store.bots.iter_mut().find(|b| b.id == bot) {
            bot.agent = agent;
            bot.model = model;
            bot.effort = effort;
            bot.access = access;
        }
    }

    // ---- Sidebar ------------------------------------------------------------

    /// The bots of the workspace shown.
    fn workspace_bots(&self) -> Vec<Bot> {
        let s = self.s();
        s.store
            .bots
            .iter()
            .filter(|b| self.workspace.is_some() && s.store.bot_workspace(b).map(|w| &w.id) == self.workspace.as_ref())
            .cloned()
            .collect()
    }

    /// Whether the workspace shown is this device's: bots run here, so
    /// another device's workspace has none.
    fn workspace_has_bots(&self) -> bool {
        let s = self.s();
        s.store.workspaces.iter().any(|w| Some(&w.id) == self.workspace.as_ref() && w.device.is_none())
    }

    fn bot_entries(&self) -> Vec<BotEntry> {
        let bots = self.workspace_bots();
        let s = self.s();
        let mut entries = Vec::new();
        for bot in &bots {
            let chat = s.store.threads.iter().find(|t| t.is_bot_chat() && t.group.is_some() && t.bot.as_deref() == Some(&bot.id));
            let updated = chat.map_or(bot.created_at, |t| t.updated_at.max(bot.created_at));
            entries.push(BotEntry::Bot(bot.clone(), chat.map(|t| t.id), updated));
        }
        for thread in s.store.threads.iter().filter(|t| t.is_group_chat() && !t.settled && self.in_active_workspace(t)) {
            let group = thread.group.as_ref().expect("a group");
            let members = group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect();
            entries.push(BotEntry::Group(thread.id, thread.title.clone(), members, thread.updated_at));
        }
        // Like a messenger: the latest conversation first.
        entries.sort_by_key(|e| {
            let (updated, key) = match e {
                BotEntry::Bot(bot, _, updated) => (*updated, bot.id.clone()),
                BotEntry::Group(id, _, _, updated) => (*updated, id.to_string()),
            };
            (std::cmp::Reverse(updated), key)
        });
        entries
    }

    /// The Bots section of the sidebar, under Chats.
    pub(crate) fn render_bots_section(&self, list: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        if !self.workspace_has_bots() {
            return list;
        }
        let theme = cx.theme().clone();
        let expanded = self.bots_expanded;
        let icon_button = |id: &'static str, icon: IconName| {
            crate::style::chrome_button(id).child(Icon::new(icon).size(ICON)).text_color(theme.muted_foreground)
        };
        let header = div()
            .id("bots-section-row")
            .group("bots-section")
            .mt(layout::SPACE_3)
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
                    .gap(layout::SPACE_1)
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(|this| this.text_color(theme.foreground))
                    .child(t("Bots"))
                    .child(Icon::new(if expanded { IconName::ChevronDown } else { IconName::ChevronRight }).size(ICON))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.bots_expanded = !this.bots_expanded;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("bots-section-actions")
                    .flex_none()
                    .flex()
                    .items_center()
                    .invisible()
                    .group_hover("bots-section", |this| this.visible())
                    .child(
                        icon_button("new-group-chat", IconName::Users)
                            .accessibility_label(t("New group chat"))
                            .on_click(cx.listener(|this, _, window, cx| this.open_group_dialog(None, window, cx)))
                            .app_tooltip(t("New group chat")),
                    )
                    .child(
                        icon_button("new-bot", IconName::Plus)
                            .accessibility_label(t("Create bot"))
                            .on_click(cx.listener(|this, _, window, cx| this.open_bot_dialog(None, window, cx)))
                            .app_tooltip(t("Create bot")),
                    ),
            );
        let mut list = list.child(header);
        if !expanded {
            return list;
        }
        let entries = self.bot_entries();
        if entries.is_empty() {
            return list.child(
                div()
                    .id("bots-empty")
                    .mx(layout::SIDEBAR_ROW_INSET)
                    .my_1()
                    .p(layout::SPACE_3)
                    .flex()
                    .flex_col()
                    .gap(layout::SPACE_2)
                    .rounded(layout::RADIUS)
                    .border_1()
                    .border_color(theme.border)
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Make a bot from an agent: give it a name, a face and instructions, then chat with it alone or with several in a group."))
                    .child(
                        div()
                            .id("bots-empty-create")
                            .flex()
                            .items_center()
                            .gap(layout::SPACE_1)
                            .text_color(theme.foreground)
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .hover(|this| this.text_color(theme.primary))
                            .child(Icon::new(IconName::Plus).size(ICON))
                            .child(t("Create bot"))
                            .on_click(cx.listener(|this, _, window, cx| this.open_bot_dialog(None, window, cx))),
                    ),
            );
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        for entry in entries {
            rows.push(self.render_bot_row(entry, cx));
        }
        list = list.child(div().flex_none().flex().flex_col().gap(px(1.)).children(rows));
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
                BotEntry::Bot(bot, chat, _) => (
                    format!("bot-{}", bot.id).into(),
                    bots::avatar(&bot.avatar, &bot.id, px(22.), cx).into_any_element(),
                    bot.name.clone(),
                    None,
                    chat.is_some() && shown == *chat,
                    chat.is_some_and(|c| !self.hub.read(cx).group_busy(c).is_empty()),
                    chat.is_some_and(|c| s.unread.contains(&c)),
                ),
                BotEntry::Group(id, title, members, _) => (
                    format!("group-{id}").into(),
                    stacked_avatars(members, px(22.), cx),
                    title.clone(),
                    None,
                    shown == Some(*id),
                    !self.hub.read(cx).group_busy(*id).is_empty(),
                    s.unread.contains(id),
                ),
            };
        drop(s);
        let menu: Box<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu> = match &entry {
            BotEntry::Bot(bot, _, _) => Box::new(bot_menu(panel.clone(), bot.id.clone())),
            BotEntry::Group(id, _, _, _) => Box::new(group_menu(panel.clone(), *id)),
        };
        let menu = std::rc::Rc::new(menu);
        let target = match &entry {
            BotEntry::Bot(bot, _, _) => Ok(bot.id.clone()),
            BotEntry::Group(id, _, _, _) => Err(*id),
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
            .h(layout::SIDEBAR_ROW + px(4.))
            .px(layout::SIDEBAR_ROW_INSET)
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .rounded(px(10.))
            .cursor_pointer()
            .text_size(TEXT)
            .when(active, |this| this.bg(theme.list_active))
            .when(!active, |this| this.hover(|this| this.bg(theme.list_hover)))
            .child(face)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(if active { theme.foreground } else { theme.foreground.opacity(0.85) })
                    .when(unread, |this| this.font_weight(FontWeight::SEMIBOLD))
                    .child(display_title(&title))
                    .children(subtitle),
            )
            .child(
                div()
                    .flex_none()
                    .relative()
                    .min_w(layout::CONTROL)
                    .h_full()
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
                                    this.child(div().size(px(7.)).rounded_full().bg(theme.primary))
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

    /// A bot's private chat before anything is said: who it is, and the composer.
    pub(crate) fn render_bot_intro(&mut self, thread_id: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        let (thread, bot) = {
            let s = self.s();
            let thread = s.thread(thread_id)?.clone();
            let bot = s.store.bot(thread.bot.as_deref()?)?.clone();
            (thread, bot)
        };
        let agent = self.model_label(&thread.agent, thread.model.as_deref(), cx);
        Some(
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .px_6()
                .pb(px(64.))
                .bg(theme.background)
                .child(bots::avatar(&bot.avatar, &bot.id, px(72.), cx))
                .child(
                    div()
                        .mt(layout::SPACE_3)
                        .text_size(rems(1.75))
                        .font_weight(FontWeight::MEDIUM)
                        .text_center()
                        .child(bot.name.clone()),
                )
                .when(!bot.description.is_empty(), |this| {
                    this.child(
                        div()
                            .mt(layout::SPACE_1)
                            .max_w(px(520.))
                            .text_size(TEXT)
                            .text_center()
                            .text_color(theme.muted_foreground)
                            .child(bot.description.clone()),
                    )
                })
                .child(
                    div()
                        .mt(layout::SPACE_2)
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_2)
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(crate::agent_icons::agent_icon(&thread.agent, crate::style::size::icon_pixels(cx), cx))
                        .child(agent)
                        .child(
                            div()
                                .id("edit-bot")
                                .ml(layout::SPACE_2)
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .cursor_pointer()
                                .hover(|this| this.text_color(theme.foreground))
                                .child(Icon::new(IconName::Pencil).size(ICON))
                                .child(t("Edit"))
                                .on_click({
                                    let id = bot.id.clone();
                                    cx.listener(move |this, _, window, cx| this.open_bot_dialog(Some(id.clone()), window, cx))
                                }),
                        ),
                )
                .child(
                    div()
                        .mt(px(28.))
                        .w_full()
                        .max_w(layout::NEW_CHAT_COMPOSER_MAX)
                        .child(self.render_composer(Some(&thread), cx)),
                )
                .into_any_element(),
        )
    }

    /// A group chat: its members, what was said, who is answering, and the composer.
    pub(crate) fn render_group_chat(&mut self, id: u64, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(thread) = self.s().thread(id).cloned() else { return div().into_any_element() };
        let group = thread.group.clone().unwrap_or_default();
        let members: Vec<Bot> = {
            let s = self.s();
            group.bots.iter().filter_map(|b| s.store.bot(b).cloned()).collect()
        };
        let busy = self.hub.read(cx).group_busy(id);

        // Keep to the newest message, unless scrolled up to read.
        let shape = (id, group.messages.len(), busy.len());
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

        // A bot's private chat: the bot, not a group.
        let solo = thread.bot.clone().and_then(|id| members.iter().find(|b| b.id == id).cloned());
        let header = div()
            .flex_none()
            .w_full()
            .h(px(44.))
            .px(layout::SPACE_6)
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .border_b_1()
            .border_color(theme.border);
        let header = match &solo {
            Some(bot) => {
                let edit = bot.id.clone();
                header
                    .child(bots::avatar(&bot.avatar, &bot.id, px(24.), cx))
                    .child(div().flex_none().text_size(TEXT).font_weight(FontWeight::MEDIUM).child(bot.name.clone()))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(bot.description.clone()),
                    )
                    .child(div().flex_1())
                    .child(
                        crate::style::chrome_button("edit-bot")
                            .child(Icon::new(IconName::Pencil).size(ICON))
                            .text_color(theme.muted_foreground)
                            .on_click(cx.listener(move |this, _, window, cx| this.open_bot_dialog(Some(edit.clone()), window, cx)))
                            .app_tooltip(t("Edit bot…")),
                    )
            }
            None => header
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
            ),
        };

        let mut messages = div()
            .w_full()
            .max_w(layout::CONTENT_MAX)
            .mx_auto()
            .px(layout::SPACE_6)
            .py(layout::SPACE_6)
            .flex()
            .flex_col();
        if group.messages.is_empty() && solo.is_none() {
            let description = self.s().store.group_of(&thread).map(|g| g.description.clone()).unwrap_or_default();
            messages = messages.child(self.render_group_intro(&thread.title, &description, &members, cx));
        }
        let mut previous: Option<&GroupMessage> = None;
        for (ix, message) in group.messages.iter().enumerate() {
            // Where a private chat's next topic starts, with a fresh context.
            if ix > 0 && group.topics.iter().skip(1).any(|topic| topic.from == ix) {
                messages = messages.child(
                    div()
                        .mt(px(24.))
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
            let gap = if follows { px(6.) } else { px(20.) };
            let element = match &message.from {
                None => div()
                    .w_full()
                    .child(self.render_item(id, ix, &ChatItem::User(UserMessage { text: message.text.clone(), images: message.images.clone(), task: message.task.clone(), ..Default::default() }), cx))
                    .into_any_element(),
                Some(bot) => self.render_bot_message(id, ix, message, members.iter().find(|b| &b.id == bot), follows, &group, cx),
            };
            messages = messages.child(div().when(ix > 0, |this| this.mt(gap)).child(element));
            previous = Some(message);
        }
        for bot in busy.iter().filter_map(|b| members.iter().find(|m| &m.id == b)) {
            messages = messages.child(
                div()
                    .mt(px(16.))
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .child(bots::avatar(&bot.avatar, &bot.id, px(28.), cx))
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.muted_foreground)
                            .child(ShimmerText::new(tf("{name} is working…", &[("name", bot.name.clone())])).id(SharedString::from(format!("typing-{}", bot.id)))),
                    ),
            );
        }

        div()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(theme.background)
            .child(header)
            .child(
                div()
                    .id("group-messages")
                    .flex_1()
                    .min_h_0()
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
            .child(
                div()
                    .w_full()
                    .max_w(layout::CONTENT_MAX)
                    .mx_auto()
                    .px(layout::SPACE_6)
                    .pb(layout::SPACE_4)
                    .pt(layout::SPACE_2)
                    .flex_none()
                    .child(self.render_composer(Some(&thread), cx)),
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

    #[allow(clippy::too_many_arguments)]
    fn render_bot_message(
        &self,
        group_id: u64,
        ix: usize,
        message: &GroupMessage,
        bot: Option<&Bot>,
        follows: bool,
        group: &bots::Chat,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let face = px(28.);
        let name = bot.map_or_else(|| t("Removed bot").to_string(), |b| b.name.clone());
        let member = message.thread.or_else(|| message.from.as_ref().and_then(|b| group.members.get(b)).copied());
        let body = if message.error {
            div()
                .px(layout::SPACE_3)
                .py(layout::SPACE_2)
                .rounded(layout::RADIUS)
                .border_1()
                .border_color(theme.danger.opacity(0.35))
                .bg(theme.danger.opacity(0.06))
                .text_size(TEXT)
                .text_color(theme.danger)
                .child(message.text.clone())
                .into_any_element()
        } else {
            div()
                .w_full()
                .min_w_0()
                .text_size(TEXT)
                .line_height(relative(1.6))
                .child(
                    crate::style::markdown(
                        SharedString::from(format!("group-{group_id}-{ix}")),
                        super::normalize_message_bold(&message.text).into_owned(),
                        cx,
                    )
                    .selectable(true),
                )
                .into_any_element()
        };
        div()
            .id(("group-message", ix))
            .group("group-message")
            .w_full()
            .flex()
            .items_start()
            .gap(layout::SPACE_3)
            .child(match (follows, bot) {
                (true, _) => div().w(face).flex_none().into_any_element(),
                (false, Some(bot)) => bots::avatar(&bot.avatar, &bot.id, face, cx).into_any_element(),
                (false, None) => bots::avatar("❔", "removed", face, cx).into_any_element(),
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .when(!follows, |this| {
                        this.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(layout::SPACE_2)
                                .text_size(TEXT)
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(name))
                                .child(div().text_color(theme.muted_foreground).child(clock_time(message.at))),
                        )
                    })
                    .child(body)
                    .when_some(member, |this, member| {
                        this.child(
                            div()
                                .id(("group-message-work", ix))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .text_size(TEXT)
                                .text_color(theme.muted_foreground)
                                .cursor_pointer()
                                .invisible()
                                .group_hover("group-message", |this| this.visible())
                                .hover(|this| this.text_color(theme.foreground))
                                .child(Icon::new(IconName::Eye).size(ICON))
                                .child(t("View its work"))
                                .on_click(cx.listener(move |this, _, window, cx| this.select_thread(member, window, cx))),
                        )
                    }),
            )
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
    use super::mention_query;

    #[test]
    fn the_mention_being_typed_is_found() {
        assert_eq!(mention_query("hi @Co").as_deref(), Some("Co"));
        assert_eq!(mention_query("@").as_deref(), Some(""));
        assert_eq!(mention_query("mail a@b"), None);
        assert_eq!(mention_query("@Code done"), None);
        assert_eq!(mention_query("nothing"), None);
    }
}
