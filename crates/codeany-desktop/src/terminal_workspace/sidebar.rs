//! Left sidebar for Terminal: two-level Group (Page) -> Terminal (Tab) tree
//! matching the Projects (`项目`) -> Threads visual grid pixel-for-pixel.
//!
//! - Level 1 (`TerminalPage`): collapsible group/folder row with folder icon,
//!   medium title, collapsed count/status badge, hover `+` (new terminal) & `...` menu.
//! - Level 2 (`TerminalTab`): indented terminal canvas row (status dot aligned
//!   under the group icon + agent/terminal glyph + truncated title + hover `...` menu).
//!   Clicking a Level-2 row opens or focuses it in the workspace's unified top tab bar.

use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon,
    button::{ButtonCustomVariant, ButtonVariants as _},
    input::Input,
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{
    i18n::t,
    project_avatar::avatar_size,
    style::{
        AppButtonStyle as _, chrome_button, layout,
        size::{ICON, TEXT},
    },
};

use super::{
    DraggedPage, DraggedPane, DraggedTab, TerminalWorkspace,
    model::{TerminalPage, TerminalTab},
};

impl TerminalWorkspace {
    /// Two-level tree of terminal groups and terminals without the outer scroll
    /// container, embedded inside the unified List sidebar layout.
    pub fn render_embedded_pages(
        &mut self,
        active_terminal_tab: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.clear_stale_drag_state(cx);
        let theme = cx.theme().clone();
        let rows = self.render_tree_rows(active_terminal_tab, cx);
        div()
            .id("terminal-pages-embedded")
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(1.))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DraggedPage>, _, cx| {
                let drag = event.drag(cx).clone();
                this.reorder_page_at(&drag.page_id, event.event.position, cx);
            }))
            .on_drop(cx.listener(|this, _: &DraggedPage, _, cx| {
                this.dragging_page = None;
                this.save_now();
                cx.notify();
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                let drag = event.drag(cx).clone();
                this.reorder_tab_vertical_at(&drag.page_id, &drag.tab_id, event.event.position, cx);
            }))
            .on_drop(cx.listener(|this, _: &DraggedTab, _, cx| {
                this.dragging_tab = None;
                this.save_now();
                cx.notify();
            }))
            .when(rows.is_empty(), |list| {
                list.child(
                    div()
                        .px(layout::SIDEBAR_ROW_INSET)
                        .py_1()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(t("No terminals yet")),
                )
            })
            .children(rows)
            .into_any_element()
    }

    /// Standalone Terminal sidebar body (used in Bottom / Left-rail sidebar layouts).
    pub fn render_sidebar(
        &mut self,
        active_terminal_tab: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.clear_stale_drag_state(cx);
        let theme = cx.theme().clone();

        let section_header = div()
            .flex_none()
            .h(layout::SIDEBAR_NAV_ROW)
            .px(layout::SIDEBAR_ROW_INSET)
            .flex()
            .items_center()
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("Terminal")),
            )
            .child(
                chrome_button("terminal-new-group")
                    .child(Icon::new(IconName::FolderPlus).size(ICON))
                    .text_color(theme.muted_foreground)
                    .accessibility_label(t("New Group"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.create_page(None, None, window, cx);
                    }))
                    .app_tooltip(t("New Group")),
            );

        let rows = self.render_tree_rows(active_terminal_tab, cx);
        let list = div()
            .id("terminal-pages-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll)
            .px(layout::SIDEBAR_INSET)
            .pt(layout::SPACE_2)
            .pb(layout::SPACE_2)
            .flex()
            .flex_col()
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DraggedPage>, _, cx| {
                let drag = event.drag(cx).clone();
                this.reorder_page_at(&drag.page_id, event.event.position, cx);
            }))
            .on_drop(cx.listener(|this, _: &DraggedPage, _, cx| {
                this.dragging_page = None;
                this.save_now();
                cx.notify();
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                let drag = event.drag(cx).clone();
                this.reorder_tab_vertical_at(&drag.page_id, &drag.tab_id, event.event.position, cx);
            }))
            .on_drop(cx.listener(|this, _: &DraggedTab, _, cx| {
                this.dragging_tab = None;
                this.save_now();
                cx.notify();
            }))
            .child(section_header)
            .when(rows.is_empty(), |list| {
                list.child(
                    div()
                        .px(layout::SIDEBAR_ROW_INSET)
                        .py_1()
                        .text_size(TEXT)
                        .text_color(theme.muted_foreground)
                        .child(t("No terminals yet")),
                )
            })
            .when(!rows.is_empty(), |list| {
                list.child(
                    div()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .children(rows),
                )
            });

        div()
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            .child(list)
            .into_any_element()
    }

    fn render_tree_rows(
        &self,
        active_terminal_tab: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(ws) = self.current_workspace() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (page_ix, page) in ws.pages.iter().enumerate() {
            out.push(self.render_page_group_row(page, page_ix, cx));
            if !page.collapsed {
                for (tab_ix, tab) in page.tabs.iter().enumerate() {
                    let selected = active_terminal_tab == Some(tab.id.as_str());
                    out.push(self.render_tab_row(page, tab, page_ix * 1000 + tab_ix, selected, cx));
                }
            }
        }
        out
    }

    /// Level-1 collapsible group row: matches `Projects` rows in `agent_panel.rs`
    /// pixel-for-pixel (without the project icon or count badge).
    fn render_page_group_row(
        &self,
        page: &TerminalPage,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let id = page.id.clone();
        let display_title = self.page_group_title(page);
        let status_kind = self.page_status_kind(&id);
        let has_cwd = page.cwd.is_some();
        let collapsed = page.collapsed;
        let is_renaming = self
            .renaming_node
            .as_ref()
            .is_some_and(|(renaming_id, _)| renaming_id == &id);
        let is_being_dragged = self.dragging_page.as_deref() == Some(id.as_str());

        let rename_seed = if page.has_custom_name() {
            page.name.clone()
        } else {
            display_title.to_string()
        };

        let title_el: AnyElement = if is_renaming {
            if let Some((_, input)) = &self.renaming_node {
                div()
                    .flex_1()
                    .min_w_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            cx.stop_propagation();
                            this.finish_node_rename(false, cx);
                        }
                    }))
                    .child(gpui_kit::component::Sizable::small(
                        Input::new(input).text_size(TEXT),
                    ))
                    .into_any_element()
            } else {
                div().flex_1().into_any_element()
            }
        } else {
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_color(theme.foreground)
                .font_weight(FontWeight::MEDIUM)
                .child(display_title.clone())
                .into_any_element()
        };

        let ws_menu = cx.entity().downgrade();
        let ws_ctx = ws_menu.clone();
        let id_menu = id.clone();
        let id_ctx = id.clone();
        let id_add = id.clone();
        let id_toggle = id.clone();
        let rename_menu = rename_seed.clone();
        let rename_ctx = rename_seed;
        let row_group: SharedString = format!("terminal-group-{id}").into();

        let page_bounds = self.page_bounds.clone();
        let measure_id = id.clone();
        let measure = canvas(
            move |bounds, _, _| {
                page_bounds.borrow_mut().insert(measure_id.clone(), bounds);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0();

        let drag_payload = DraggedPage {
            page_id: id.clone(),
            title: display_title,
            agent: None,
        };
        let drag_start_id = id.clone();
        let ws_drag = cx.entity().downgrade();
        let drop_tab_page_id = id.clone();
        let drop_pane_page_id = id.clone();

        div()
            .id(SharedString::from(format!("terminal-page-{id}")))
            .group(row_group.clone())
            .relative()
            .when(ix > 0, |this| this.mt(layout::SPACE_1))
            .h(layout::SIDEBAR_NAV_ROW)
            .flex_none()
            .pl(layout::SIDEBAR_ROW_INSET)
            .pr(layout::SPACE_2)
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .rounded(layout::RADIUS)
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .cursor_pointer()
            .text_size(TEXT)
            .when(is_being_dragged, |this| {
                this.opacity(0.38)
                    .bg(theme.primary.opacity(0.08))
                    .border_color(theme.primary.opacity(0.35))
            })
            .when(!is_being_dragged, |this| {
                this.hover(|this| this.bg(theme.list_hover))
            })
            .when(!is_renaming, |this| {
                this.on_drag(drag_payload, move |drag, _, _, cx| {
                    let _ = ws_drag.update(cx, |this, cx| {
                        this.dragging_page = Some(drag_start_id.clone());
                        cx.notify();
                    });
                    cx.new(|_| drag.clone())
                })
            })
            .drag_over::<DraggedTab>(|style, _, _, cx| {
                let theme = cx.theme();
                style
                    .bg(theme.primary.opacity(0.12))
                    .border_color(theme.primary.opacity(0.75))
            })
            .on_drop(cx.listener(move |this, drag: &DraggedTab, window, cx| {
                this.move_tab_to_page(&drag.page_id, &drag.tab_id, &drop_tab_page_id, window, cx);
            }))
            .drag_over::<DraggedPane>(|style, _, _, cx| {
                let theme = cx.theme();
                style
                    .bg(theme.primary.opacity(0.12))
                    .border_color(theme.primary.opacity(0.75))
            })
            .on_drop(cx.listener(move |this, drag: &DraggedPane, window, cx| {
                this.move_pane_to_tab(drag, &drop_pane_page_id, None, window, cx);
            }))
            .child(measure)
            .child(
                div()
                    .w(px(8.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(collapsed && status_kind.is_some(), |this| {
                        this.child(render_group_status_dot(status_kind, ix, cx))
                    }),
            )
            .child(title_el)
            .when(!is_renaming, |row| {
                let action_btn = |btn_id: &'static str, icon: IconName| {
                    chrome_button(btn_id)
                        .size(layout::CONTROL)
                        .w(layout::CONTROL)
                        .h(layout::CONTROL)
                        .child(Icon::new(icon).size(ICON).text_color(theme.muted_foreground))
                };
                row.child(
                    div()
                        .flex_none()
                        .relative()
                        .group_hover(row_group.clone(), |this| this.min_w(layout::CONTROL * 2.))
                        .h_full()
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .id(SharedString::from(format!("terminal-page-actions-{id}")))
                                .absolute()
                                .right(px(0.))
                                .top_0()
                                .h_full()
                                .flex()
                                .items_center()
                                .justify_end()
                                .invisible()
                                .group_hover(row_group, |this| this.visible())
                                .child(
                                    action_btn("terminal-page-menu", IconName::Ellipsis)
                                        .on_click(|_, _, cx| cx.stop_propagation())
                                        .dropdown_menu(move |menu, _, _| {
                                            build_page_menu(
                                                menu,
                                                ws_menu.clone(),
                                                id_menu.clone(),
                                                rename_menu.clone(),
                                                has_cwd,
                                            )
                                        }),
                                )
                                .child(
                                    action_btn("terminal-page-add", IconName::SquarePen)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.new_tab_in_page(&id_add, window, cx);
                                        }))
                                        .app_tooltip(t("New Terminal")),
                                ),
                        ),
                )
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_page_collapsed(&id_toggle, cx);
            }))
            .context_menu(move |menu, _, _| {
                build_page_menu(
                    menu,
                    ws_ctx.clone(),
                    id_ctx.clone(),
                    rename_ctx.clone(),
                    has_cwd,
                )
            })
            .into_any_element()
    }

    /// Level-2 terminal canvas row underneath a group (matches `render_thread_row`
    /// inside `Projects` pixel-for-pixel).
    fn render_tab_row(
        &self,
        page: &TerminalPage,
        tab: &TerminalTab,
        ix: usize,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let page_id = page.id.clone();
        let tab_id = tab.id.clone();
        let display_title = self.tab_display_title(tab);
        let status_kind = self.tab_status_kind(tab);
        let primary_agent = self.tab_primary_agent(tab);
        let is_renaming = self
            .renaming_tab
            .as_ref()
            .is_some_and(|(rp, rt, _)| rp == &page_id && rt == &tab_id);
        let is_being_dragged = self.dragging_tab.as_deref() == Some(tab_id.as_str());

        let icon_size = crate::style::size::icon_pixels(cx);
        let avatar_width = avatar_size(cx);
        let agent_icon_offset = px(-4.);
        let menu_background = theme
            .sidebar
            .opacity(1.)
            .blend(if selected { theme.list_active } else { theme.list_hover });

        let rename_seed = tab
            .title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| display_title.to_string());

        let status_dot = render_status_dot(status_kind, ix, cx);

        let glyph: AnyElement = if let Some(agent) = primary_agent.as_deref() {
            crate::agent_icons::agent_icon(agent, icon_size, cx)
        } else {
            crate::icons::terminal()
                .size(icon_size)
                .text_color(theme.muted_foreground)
                .into_any_element()
        };

        let title_el: AnyElement = if is_renaming {
            if let Some((_, _, input)) = &self.renaming_tab {
                div()
                    .flex_1()
                    .min_w_0()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            cx.stop_propagation();
                            this.finish_tab_rename(false, cx);
                        }
                    }))
                    .child(gpui_kit::component::Sizable::small(
                        Input::new(input).text_size(TEXT),
                    ))
                    .into_any_element()
            } else {
                div().flex_1().into_any_element()
            }
        } else {
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(if selected {
                    theme.foreground
                } else {
                    theme.foreground.opacity(0.8)
                })
                .when(selected, |this| this.font_weight(FontWeight::MEDIUM))
                .child(display_title.clone())
                .into_any_element()
        };

        let ws_menu = cx.entity().downgrade();
        let ws_ctx = ws_menu.clone();
        let pid_menu = page_id.clone();
        let tid_menu = tab_id.clone();
        let pid_ctx = page_id.clone();
        let tid_ctx = tab_id.clone();
        let rename_menu = rename_seed.clone();
        let rename_ctx = rename_seed.clone();
        let row_group: SharedString = format!("terminal-tab-row-{tab_id}").into();

        let first_line = div()
            .h(layout::SIDEBAR_ROW)
            .flex()
            .items_center()
            .gap(layout::SPACE_2)
            .child(
                div()
                    .w(avatar_width)
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(status_dot),
            )
            .child(
                div()
                    .flex_none()
                    .ml(agent_icon_offset)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(glyph),
            )
            .child(title_el)
            .when(!is_renaming, |row| {
                row.child(
                    div()
                        .flex_none()
                        .relative()
                        .group_hover(row_group.clone(), |this| this.min_w(layout::CONTROL))
                        .h_full()
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .id(SharedString::from(format!("terminal-tab-actions-{tab_id}")))
                                .absolute()
                                .right(px(0.))
                                .top_0()
                                .h_full()
                                .flex()
                                .items_center()
                                .invisible()
                                .group_hover(row_group.clone(), |this| this.visible())
                                .child(
                                    chrome_button("terminal-tab-menu")
                                        .custom(
                                            ButtonCustomVariant::new(cx)
                                                .color(menu_background)
                                                .hover(menu_background)
                                                .active(menu_background)
                                                .foreground(theme.muted_foreground)
                                                .shadow(false),
                                        )
                                        .child(Icon::new(IconName::Ellipsis).size(ICON))
                                        .text_color(theme.muted_foreground)
                                        .on_click(|_, _, cx| cx.stop_propagation())
                                        .dropdown_menu(move |menu, _, _| {
                                            build_tab_menu(
                                                menu,
                                                ws_menu.clone(),
                                                pid_menu.clone(),
                                                tid_menu.clone(),
                                                rename_menu.clone(),
                                            )
                                        }),
                                ),
                        ),
                )
            });

        let click_page_id = page_id.clone();
        let click_tab_id = tab_id.clone();
        let click_rename = rename_seed;
        let tab_bounds = self.tab_bounds.clone();
        let measure_id = tab_id.clone();
        let measure = canvas(
            move |bounds, _, _| {
                tab_bounds.borrow_mut().insert(measure_id.clone(), bounds);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0();

        let drag_payload = DraggedTab {
            page_id: page_id.clone(),
            tab_id: tab_id.clone(),
            title: display_title,
            agent: primary_agent,
        };
        let drag_start_id = tab_id.clone();
        let ws_drag = cx.entity().downgrade();
        let drop_pane_page_id = page_id;
        let drop_pane_tab_id = tab_id.clone();

        div()
            .id(SharedString::from(format!("terminal-tab-row-{tab_id}")))
            .group(row_group)
            .relative()
            .flex_none()
            .px(layout::SIDEBAR_ROW_INSET)
            .flex()
            .flex_col()
            .rounded(px(10.))
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .cursor_pointer()
            .text_size(TEXT)
            .when(is_being_dragged, |this| {
                this.opacity(0.38)
                    .bg(theme.primary.opacity(0.08))
                    .border_color(theme.primary.opacity(0.35))
            })
            .when(!is_being_dragged && selected, |this| this.bg(theme.list_active))
            .when(!is_being_dragged && !selected, |this| {
                this.hover(|this| this.bg(theme.list_hover))
            })
            .when(!is_renaming, |this| {
                this.on_drag(drag_payload, move |drag, _, _, cx| {
                    let _ = ws_drag.update(cx, |this, cx| {
                        this.dragging_tab = Some(drag_start_id.clone());
                        cx.notify();
                    });
                    cx.new(|_| drag.clone())
                })
            })
            .drag_over::<DraggedPane>(|style, _, _, cx| {
                let theme = cx.theme();
                style
                    .bg(theme.primary.opacity(0.12))
                    .border_color(theme.primary.opacity(0.75))
            })
            .on_drop(cx.listener(move |this, drag: &DraggedPane, window, cx| {
                this.move_pane_to_tab(
                    drag,
                    &drop_pane_page_id,
                    Some(&drop_pane_tab_id),
                    window,
                    cx,
                );
            }))
            .child(measure)
            .child(first_line)
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.click_count() == 2 {
                    this.start_tab_rename(
                        click_page_id.clone(),
                        click_tab_id.clone(),
                        click_rename.clone(),
                        window,
                        cx,
                    );
                } else {
                    this.select_tab_by_id(&click_page_id, &click_tab_id, window, cx);
                }
            }))
            .context_menu(move |menu, _, _| {
                build_tab_menu(
                    menu,
                    ws_ctx.clone(),
                    pid_ctx.clone(),
                    tid_ctx.clone(),
                    rename_ctx.clone(),
                )
            })
            .into_any_element()
    }
}

fn status_color(status: Option<&'static str>, theme: &gpui_kit::component::Theme) -> Hsla {
    match status {
        Some("working") => theme.success,
        Some("waiting") => theme.warning,
        Some("error") => theme.danger,
        Some("done") => theme.primary,
        _ => theme.muted_foreground.opacity(0.35),
    }
}

fn render_group_status_dot(status: Option<&'static str>, ix: usize, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let color = status_color(status, theme);
    let dot = div()
        .id(("terminal-page-status-dot", ix))
        .size(px(7.))
        .rounded_full()
        .bg(color);
    if status == Some("working") {
        dot.with_animation(
            ("terminal-page-status-dot-pulse", ix),
            Animation::new(Duration::from_millis(1200))
                .repeat()
                .with_easing(pulsating_between(0.35, 1.)),
            |dot, delta| dot.opacity(delta),
        )
        .into_any_element()
    } else {
        dot.into_any_element()
    }
}

fn render_status_dot(status: Option<&'static str>, ix: usize, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let color = status_color(status, theme);
    let dot = div()
        .id(("terminal-status-dot", ix))
        .size(px(7.))
        .rounded_full()
        .bg(color);
    if status == Some("working") {
        dot.with_animation(
            ("terminal-status-dot-pulse", ix),
            Animation::new(Duration::from_millis(1200))
                .repeat()
                .with_easing(pulsating_between(0.35, 1.)),
            |dot, delta| dot.opacity(delta),
        )
        .into_any_element()
    } else {
        dot.into_any_element()
    }
}

fn build_page_menu(
    menu: PopupMenu,
    ws: WeakEntity<TerminalWorkspace>,
    page_id: String,
    rename_seed: String,
    has_cwd: bool,
) -> PopupMenu {
    let ws_tab = ws.clone();
    let ws_ren = ws.clone();
    let ws_dup = ws.clone();
    let ws_cwd = ws.clone();
    let pid_tab = page_id.clone();
    let pid_ren = page_id.clone();
    let pid_dup = page_id.clone();
    let pid_cwd = page_id.clone();

    let mut menu = menu
        .item(crate::style::menu_item(t("New Terminal")).on_click(move |_, window, cx| {
            let _ = ws_tab.update(cx, |this, cx| {
                this.new_tab_in_page(&pid_tab, window, cx);
            });
        }))
        .separator()
        .item(crate::style::menu_item(t("Rename")).on_click(move |_, window, cx| {
            let _ = ws_ren.update(cx, |this, cx| {
                this.start_page_rename(pid_ren.clone(), rename_seed.clone(), window, cx);
            });
        }))
        .item(crate::style::menu_item(t("Duplicate")).on_click(move |_, window, cx| {
            let _ = ws_dup.update(cx, |this, cx| {
                this.duplicate_page(&pid_dup, window, cx);
            });
        }))
        .separator()
        .item(crate::style::menu_item(t("Set Folder…")).on_click(move |_, window, cx| {
            let _ = ws_cwd.update(cx, |this, cx| {
                this.pick_page_cwd(pid_cwd.clone(), window, cx);
            });
        }));

    if has_cwd {
        let ws_clear = ws.clone();
        let pid_clear = page_id.clone();
        menu = menu.item(crate::style::menu_item(t("Clear Folder")).on_click(move |_, _, cx| {
            let _ = ws_clear.update(cx, |this, cx| {
                this.clear_page_cwd(&pid_clear, cx);
            });
        }));
    }

    let ws_del = ws;
    let pid_del = page_id;
    menu.separator().item(
        crate::style::menu_item(t("Delete")).on_click(move |_, window, cx| {
            let _ = ws_del.update(cx, |this, cx| {
                this.delete_page(&pid_del, window, cx);
            });
        }),
    )
}

fn build_tab_menu(
    menu: PopupMenu,
    ws: WeakEntity<TerminalWorkspace>,
    page_id: String,
    tab_id: String,
    rename_seed: String,
) -> PopupMenu {
    let ws_ren = ws.clone();
    let ws_dup = ws.clone();
    let ws_del = ws;
    let pid_ren = page_id.clone();
    let tid_ren = tab_id.clone();
    let pid_dup = page_id.clone();
    let tid_dup = tab_id.clone();
    let pid_del = page_id;
    let tid_del = tab_id;

    menu.item(crate::style::menu_item(t("Rename")).on_click(move |_, window, cx| {
        let _ = ws_ren.update(cx, |this, cx| {
            this.start_tab_rename(
                pid_ren.clone(),
                tid_ren.clone(),
                rename_seed.clone(),
                window,
                cx,
            );
        });
    }))
    .item(crate::style::menu_item(t("Duplicate")).on_click(move |_, window, cx| {
        let _ = ws_dup.update(cx, |this, cx| {
            this.duplicate_tab_by_id(&pid_dup, &tid_dup, window, cx);
        });
    }))
    .separator()
    .item(crate::style::menu_item(t("Delete")).on_click(move |_, window, cx| {
        let _ = ws_del.update(cx, |this, cx| {
            this.delete_tab_by_id(&pid_del, &tid_del, window, cx);
        });
    }))
}
