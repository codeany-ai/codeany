//! Header multi-tab strip and card-based recursive split-pane terminal canvas.

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon,
    button::{Button, ButtonVariants as _},
    input::Input,
    menu::ContextMenuExt as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::{
    i18n::t,
    style::{
        AppButtonStyle as _, chrome_button, layout,
        size::{TAB_ACTION_ICON, TEXT},
    },
};

use super::{
    DraggedPane, DraggedTab, FloatingPaneDrag, FloatingPaneResize, FloatingResizeEdge,
    SplitDividerDrag, TerminalWorkspace,
    model::{FloatingPane, PaneDropZone, PaneNode, SplitAxis, WorkspaceTerminals},
};

const SPLIT_GAP: Pixels = px(8.);
const PANE_CARD_RADIUS: Pixels = px(10.);
const PANE_HEADER_HEIGHT: Pixels = px(34.);

impl TerminalWorkspace {
    /// Browser-style multi-tab strip for the active terminal page: tab icons,
    /// inline rename, context menu, and `+` new tab button.
    pub fn render_header_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        const RADIUS: Pixels = px(8.);
        const RULE_HEIGHT: Pixels = px(14.);
        const TAB_MAX_WIDTH: Pixels = px(210.);
        const TAB_MIN_WIDTH: Pixels = px(120.);
        self.clear_stale_drag_state(cx);
        let theme = cx.theme().clone();

        let Some(page) = self
            .current_workspace()
            .and_then(WorkspaceTerminals::active_page)
            .cloned()
        else {
            return div()
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .child(Self::header_drag_region("terminal-empty-drag"))
                .into_any_element();
        };

        let active = page.active_tab.min(page.tabs.len().saturating_sub(1));
        let count = page.tabs.len();
        let page_id = page.id.clone();
        if count > 0 {
            let key = (page_id.clone(), count, active);
            if self.last_header_tab.as_ref() != Some(&key) {
                self.last_header_tab = Some(key);
                if active == 0 {
                    self.tabs_scroll.set_offset(point(px(0.), px(0.)));
                } else {
                    self.tabs_scroll.scroll_to_item(active);
                }
            }
        }

        let tabs_page_id = page_id.clone();
        let new_tab_drop_page_id = page_id.clone();
        let tabs_strip = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .flex()
            .items_center()
            .pl(layout::SPACE_2)
            .child(
                div()
                    .id("terminal-tabs")
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .overflow_x_scroll()
                    .track_scroll(&self.tabs_scroll)
                    .on_drag_move(cx.listener(move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                        let drag = event.drag(cx).clone();
                        if drag.page_id == tabs_page_id && event.bounds.contains(&event.event.position) {
                            this.reorder_tab_at(&drag.page_id, &drag.tab_id, event.event.position, cx);
                        }
                    }))
                    .on_drop(cx.listener(|this, _: &DraggedTab, _, cx| {
                        this.dragging_tab = None;
                        this.save_now();
                        cx.notify();
                    }))
                    .children(page.tabs.iter().enumerate().map(|(ix, tab)| {
                let selected = ix == active;
                let rule = ix + 1 < count && !selected && ix + 1 != active;
                let tab_id = tab.id.clone();
                let title = self.tab_display_title(tab);
                let pane_ids = tab.all_pane_ids();
                let is_renaming = self
                    .renaming_tab
                    .as_ref()
                    .is_some_and(|(rp, rt, _)| rp == &page_id && rt == &tab_id);
                let is_being_dragged = self.dragging_tab.as_deref() == Some(tab_id.as_str());
                let has_waiting = pane_ids
                    .iter()
                    .any(|pid| self.pane_status_kind(pid) == Some("waiting"));
                let has_working = pane_ids
                    .iter()
                    .any(|pid| self.pane_status_kind(pid) == Some("working"));

                let tab_icon = self.render_tab_icon_cluster(
                    &pane_ids,
                    &tab.focused_pane,
                    selected,
                    has_waiting,
                    has_working,
                    cx,
                );

                let ws_weak = cx.entity().downgrade();
                let ws_drag = ws_weak.clone();
                let page_id_click = page_id.clone();
                let tab_id_click = tab_id.clone();
                let title_click = title.to_string();
                let tab_bounds = self.tab_bounds.clone();
                let measure_tab_id = tab_id.clone();
                let measure = canvas(
                    move |bounds, _, _| {
                        tab_bounds.borrow_mut().insert(measure_tab_id.clone(), bounds);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0();

                let drag_payload = DraggedTab {
                    page_id: page_id.clone(),
                    tab_id: tab_id.clone(),
                    title: title.clone(),
                    agent: self.pane_agent(&tab.focused_pane),
                };
                let drag_start_tab_id = tab_id.clone();
                let drop_pane_page_id = page_id.clone();
                let drop_pane_tab_id = tab_id.clone();

                div()
                    .id(SharedString::from(format!("terminal-tab-{tab_id}")))
                    .group(SharedString::from(format!("terminal-tab-{tab_id}")))
                    .relative()
                    .w(TAB_MAX_WIDTH)
                    .flex_shrink(1.)
                    .min_w(TAB_MIN_WIDTH)
                    .h(layout::CONTROL)
                    .pl_2p5()
                    .pr_1p5()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(RADIUS)
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .text_size(TEXT)
                    .cursor_pointer()
                    .map(|this| {
                        if is_being_dragged {
                            this.opacity(0.38)
                                .bg(theme.primary.opacity(0.08))
                                .border_color(theme.primary.opacity(0.35))
                                .text_color(theme.foreground)
                        } else if selected {
                            this.bg(theme.background)
                                .border_color(theme.border)
                                .text_color(theme.foreground)
                        } else {
                            this.text_color(theme.muted_foreground)
                                .hover(|this| this.bg(theme.list_hover).text_color(theme.foreground))
                        }
                    })
                    .when(!is_renaming, |this| {
                        this.on_drag(drag_payload, move |drag, _, _, cx| {
                            let _ = ws_drag.update(cx, |this, cx| {
                                this.dragging_tab = Some(drag_start_tab_id.clone());
                                cx.notify();
                            });
                            cx.new(|_| drag.clone())
                        })
                    })
                    .drag_over::<DraggedPane>(|style, _, _, cx| {
                        let theme = cx.theme();
                        style
                            .bg(theme.primary.opacity(0.14))
                            .border_color(theme.primary.opacity(0.8))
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
                    .child(tab_icon)
                    .child(if is_renaming {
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
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(title.clone())
                            .into_any_element()
                    })
                    .child(
                        div()
                            .id(("terminal-tab-close", ix))
                            .size(px(18.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .text_color(theme.muted_foreground)
                            .hover(|this| {
                                this.bg(theme.foreground.opacity(0.1))
                                    .text_color(theme.foreground)
                            })
                            .child(Icon::new(IconName::X).size(TAB_ACTION_ICON))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab(Some(ix), window, cx);
                            })),
                    )
                    .when(rule, |this| {
                        this.child(
                            div()
                                .absolute()
                                .right(px(-3.))
                                .top((layout::CONTROL - RULE_HEIGHT) / 2.)
                                .w(px(1.))
                                .h(RULE_HEIGHT)
                                .bg(theme.border),
                        )
                    })
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        if event.click_count() == 2 {
                            this.start_tab_rename(
                                page_id_click.clone(),
                                tab_id_click.clone(),
                                title_click.clone(),
                                window,
                                cx,
                            );
                        } else {
                            this.select_tab(ix, window, cx);
                        }
                    }))
                    .context_menu({
                        let page_id = page_id.clone();
                        let tab_id = tab_id.clone();
                        let title = title.to_string();
                        move |menu, _, _| {
                            let ws1 = ws_weak.clone();
                            let ws2 = ws_weak.clone();
                            let ws3 = ws_weak.clone();
                            let ws4 = ws_weak.clone();
                            let ws5 = ws_weak.clone();
                            let ws6 = ws_weak.clone();
                            let p1 = page_id.clone();
                            let t1 = tab_id.clone();
                            let title1 = title.clone();
                            menu.item(crate::style::menu_item(t("Rename")).on_click(move |_, window, cx| {
                                let _ = ws1.update(cx, |this, cx| {
                                    this.start_tab_rename(p1.clone(), t1.clone(), title1.clone(), window, cx);
                                });
                            }))
                            .item(crate::style::menu_item(t("Duplicate Tab")).on_click(move |_, window, cx| {
                                let _ = ws2.update(cx, |this, cx| {
                                    this.duplicate_tab(ix, window, cx);
                                });
                            }))
                            .separator()
                            .item(crate::style::menu_item(t("Close Tab")).on_click(move |_, window, cx| {
                                let _ = ws3.update(cx, |this, cx| {
                                    this.close_tab(Some(ix), window, cx);
                                });
                            }))
                            .item(
                                crate::style::menu_item(t("Close Other Tabs"))
                                    .disabled(count < 2)
                                    .on_click(move |_, window, cx| {
                                        let _ = ws4.update(cx, |this, cx| {
                                            this.close_other_tabs(ix, window, cx);
                                        });
                                    }),
                            )
                            .item(
                                crate::style::menu_item(t("Close Tabs to the Right"))
                                    .disabled(ix + 1 >= count)
                                    .on_click(move |_, window, cx| {
                                        let _ = ws5.update(cx, |this, cx| {
                                            this.close_tabs_to_right(ix, window, cx);
                                        });
                                    }),
                            )
                            .separator()
                            .item(crate::style::menu_item(t("Reopen Closed Tab")).on_click(move |_, window, cx| {
                                let _ = ws6.update(cx, |this, cx| {
                                    this.reopen_tab(window, cx);
                                });
                            }))
                        }
                    })
            })),
            )
            .child(
                div()
                    .id("new-terminal-tab-drop")
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .pl_1()
                    .rounded(RADIUS)
                    .drag_over::<DraggedPane>(|style, _, _, cx| {
                        let theme = cx.theme();
                        style.bg(theme.primary.opacity(0.14))
                    })
                    .on_drop(cx.listener(move |this, drag: &DraggedPane, window, cx| {
                        this.move_pane_to_tab(drag, &new_tab_drop_page_id, None, window, cx);
                    }))
                    .child(
                        chrome_button("new-terminal-tab")
                            .text_color(theme.muted_foreground)
                            .child(Icon::new(IconName::Plus).size(TAB_ACTION_ICON))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.new_tab(window, cx);
                            }))
                            .app_tooltip(t("New Tab (⌘T)")),
                    ),
            )
            .child(Self::header_drag_region("terminal-tabs-drag"));

        tabs_strip.into_any_element()
    }

    fn render_tab_icon_cluster(
        &self,
        pane_ids: &[String],
        focused_pane: &str,
        selected: bool,
        has_waiting: bool,
        has_working: bool,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let dot_color = if has_waiting {
            Some(theme.warning)
        } else if has_working {
            Some(theme.success)
        } else {
            None
        };

        // Focused pane determines primary icon; if focused on a plain shell, show
        // the clean toolbar terminal icon rather than another pane's agent.
        let focused_agent = self.pane_agent(focused_pane);
        let Some(first_agent) = focused_agent else {
            return div()
                .relative()
                .flex_none()
                .flex()
                .items_center()
                .child(
                    crate::icons::terminal()
                        .size(px(15.))
                        .text_color(theme.muted_foreground),
                )
                .when_some(dot_color, |d, color| {
                    d.child(
                        div()
                            .absolute()
                            .bottom(px(-1.))
                            .right(px(-2.))
                            .size(px(5.5))
                            .rounded_full()
                            .bg(color),
                    )
                })
                .into_any_element();
        };

        let mut agents: Vec<String> = vec![first_agent];
        for id in pane_ids {
            if id != focused_pane && agents.len() < 3 {
                if let Some(a) = self.pane_agent(id) {
                    if !agents.contains(&a) {
                        agents.push(a);
                    }
                }
            }
        }

        if agents.len() == 1 {
            let icon = crate::agent_icons::agent_icon(&agents[0], px(15.), cx);
            return div()
                .relative()
                .flex_none()
                .flex()
                .items_center()
                .child(icon)
                .when_some(dot_color, |d, color| {
                    d.child(
                        div()
                            .absolute()
                            .bottom(px(-1.))
                            .right(px(-2.))
                            .size(px(5.5))
                            .rounded_full()
                            .bg(color),
                    )
                })
                .into_any_element();
        }

        let tile = px(18.);
        let step = px(9.);
        let total_w = tile + step * (agents.len().saturating_sub(1) as f32);
        let tile_bg = if selected { theme.background } else { theme.tab_bar };

        div()
            .relative()
            .flex_none()
            .w(total_w)
            .h(tile)
            .children(agents.iter().enumerate().rev().map(|(i, agent)| {
                let glyph = crate::agent_icons::agent_icon(agent, px(13.), cx);
                div()
                    .absolute()
                    .top_0()
                    .left(step * i as f32)
                    .size(tile)
                    .rounded(px(5.))
                    .bg(tile_bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .child(glyph)
            }))
            .when_some(dot_color, |d, color| {
                d.child(
                    div()
                        .absolute()
                        .bottom(px(-1.))
                        .right(px(-1.))
                        .size(px(5.5))
                        .rounded_full()
                        .bg(color),
                )
            })
            .into_any_element()
    }

    pub(crate) fn render_pane_glyph(
        &self,
        pane_id: &str,
        size: Pixels,
        cx: &App,
    ) -> AnyElement {
        if let Some(agent) = self.pane_agent(pane_id) {
            return crate::agent_icons::agent_icon(&agent, size, cx);
        }
        let theme = cx.theme();
        crate::icons::terminal()
            .size(size)
            .text_color(theme.muted_foreground)
            .into_any_element()
    }

    /// Main terminal area: Rex-style rounded pane cards separated by soft
    /// drag-to-resize gutters, native drag-to-split/swap drop zones, and floating panes.
    pub fn render_canvas(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.clear_stale_drag_state(cx);
        let theme = cx.theme().clone();
        self.ensure_active_tab_panes_spawned(cx);

        let active_ctx = self
            .current_workspace()
            .and_then(WorkspaceTerminals::active_page)
            .and_then(|page| page.active_tab().cloned().map(|tab| (page.id.clone(), tab)));

        let Some((page_id, tab)) = active_ctx else {
            return self.render_empty_state(cx);
        };

        let tab_id = tab.id.clone();
        let pane_count = tab.root.leaf_count();
        let focused_pane = tab.focused_pane.clone();
        let zoomed_pane = tab.zoomed_pane.clone();
        let floating_panes = tab.floating_panes.clone();

        let body = if let Some(zoomed_id) = zoomed_pane.as_deref() {
            self.render_leaf_pane(
                &page_id,
                &tab_id,
                zoomed_id,
                true,
                pane_count > 1,
                true,
                window,
                cx,
            )
        } else {
            self.render_pane_node(
                &page_id,
                &tab_id,
                &tab.root,
                &focused_pane,
                pane_count > 1,
                window,
                cx,
            )
        };

        let canvas_bounds_ref = self.canvas_bounds.clone();
        let measure_canvas = canvas(
            move |bounds, _, _| {
                *canvas_bounds_ref.borrow_mut() = Some(bounds);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0();

        let visible_floating: Vec<AnyElement> = floating_panes
            .iter()
            .filter(|fp| !fp.minimized)
            .map(|fp| {
                let is_focused = fp.id == focused_pane;
                self.render_floating_pane(&page_id, &tab_id, fp, is_focused, window, cx)
            })
            .collect();

        let minimized_bar = self.render_minimized_floating_bar(&floating_panes, cx);

        div()
            .id("terminal-canvas")
            .relative()
            .size_full()
            .p(SPLIT_GAP)
            .bg(theme.tab_bar)
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<SplitDividerDrag>, _, cx| {
                let drag = event.drag(cx).clone();
                this.active_split_drag = Some(drag.split_id.clone());
                this.resize_split_at(&drag.split_id, drag.axis, event.event.position, cx);
            }))
            .on_drop(cx.listener(|this, _: &SplitDividerDrag, _, cx| {
                this.active_split_drag = None;
                cx.notify();
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DraggedPane>, _, cx| {
                let drag = event.drag(cx).clone();
                this.update_pane_drop_target(&drag.pane_id, event.event.position, cx);
            }))
            .on_drop(cx.listener(|this, drag: &DraggedPane, window, cx| {
                this.commit_pane_drop(drag, window, cx);
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<FloatingPaneDrag>, _, cx| {
                let drag = event.drag(cx);
                let pane_id = drag.pane_id.clone();
                let grab_offset = drag.grab_offset.get();
                this.move_floating_pane_at(&pane_id, grab_offset, event.event.position, cx);
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<FloatingPaneResize>, _, cx| {
                let drag = event.drag(cx).clone();
                this.resize_floating_pane_at(&drag.pane_id, drag.edge, event.event.position, cx);
            }))
            .child(
                div()
                    .relative()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .child(measure_canvas)
                    .child(body)
                    .children(visible_floating)
                    .when_some(minimized_bar, |el, bar| el.child(bar)),
            )
            .into_any_element()
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        div()
            .size_full()
            .bg(theme.tab_bar)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                crate::icons::terminal()
                    .size(px(28.))
                    .text_color(theme.muted_foreground.opacity(0.6)),
            )
            .child(
                div()
                    .text_size(TEXT)
                    .text_color(theme.muted_foreground)
                    .child(t("No terminal pages yet")),
            )
            .child(
                Button::new("terminal-empty-new-page")
                    .primary()
                    .app_label(t("New Page"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.create_page(None, None, window, cx);
                    })),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pane_node(
        &self,
        page_id: &str,
        tab_id: &str,
        node: &PaneNode,
        focused_pane: &str,
        is_split: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            PaneNode::Leaf { id, .. } => {
                let is_focused = id == focused_pane;
                self.render_leaf_pane(page_id, tab_id, id, is_focused, is_split, false, window, cx)
            }
            PaneNode::Split {
                id,
                axis,
                ratio,
                first,
                second,
            } => {
                let theme = cx.theme().clone();
                let split_id = id.clone();
                let split_bounds = self.split_bounds.clone();
                let ratio = ratio.clamp(super::model::MIN_SPLIT_RATIO, super::model::MAX_SPLIT_RATIO);

                let first_el =
                    self.render_pane_node(page_id, tab_id, first, focused_pane, is_split, window, cx);
                let second_el =
                    self.render_pane_node(page_id, tab_id, second, focused_pane, is_split, window, cx);

                let drag_info = SplitDividerDrag {
                    split_id: split_id.clone(),
                    axis: *axis,
                };
                let reset_id = split_id.clone();
                let is_dragging_split = self.active_split_drag.as_deref() == Some(split_id.as_str());
                let ws_split_drag = cx.entity().downgrade();
                let drag_start_split_id = split_id.clone();

                // Soft gap gutter between pane cards; shows a crisp pill on hover or active drag.
                let divider = match axis {
                    SplitAxis::Horizontal => div()
                        .id(SharedString::from(format!("split-gutter-{split_id}")))
                        .group(SharedString::from(format!("split-gutter-{split_id}")))
                        .flex_none()
                        .w(SPLIT_GAP)
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor(CursorStyle::ResizeLeftRight)
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            if event.click_count == 2 {
                                cx.stop_propagation();
                                this.reset_split_ratio(&reset_id, cx);
                            }
                        }))
                        .on_drag(drag_info, move |drag, _, _, cx| {
                            let _ = ws_split_drag.update(cx, |this, cx| {
                                this.active_split_drag = Some(drag_start_split_id.clone());
                                cx.notify();
                            });
                            cx.new(|_| drag.clone())
                        })
                        .child(
                            div()
                                .w(px(3.))
                                .h(px(36.))
                                .rounded_full()
                                .bg(if is_dragging_split {
                                    theme.primary.opacity(0.75)
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .group_hover(
                                    SharedString::from(format!("split-gutter-{split_id}")),
                                    |d| d.bg(theme.primary.opacity(0.5)),
                                ),
                        ),
                    SplitAxis::Vertical => div()
                        .id(SharedString::from(format!("split-gutter-{split_id}")))
                        .group(SharedString::from(format!("split-gutter-{split_id}")))
                        .flex_none()
                        .h(SPLIT_GAP)
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor(CursorStyle::ResizeUpDown)
                        .on_mouse_down(MouseButton::Left, cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            if event.click_count == 2 {
                                cx.stop_propagation();
                                this.reset_split_ratio(&reset_id, cx);
                            }
                        }))
                        .on_drag(drag_info, move |drag, _, _, cx| {
                            let _ = ws_split_drag.update(cx, |this, cx| {
                                this.active_split_drag = Some(drag_start_split_id.clone());
                                cx.notify();
                            });
                            cx.new(|_| drag.clone())
                        })
                        .child(
                            div()
                                .h(px(3.))
                                .w(px(36.))
                                .rounded_full()
                                .bg(if is_dragging_split {
                                    theme.primary.opacity(0.75)
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .group_hover(
                                    SharedString::from(format!("split-gutter-{split_id}")),
                                    |d| d.bg(theme.primary.opacity(0.5)),
                                ),
                        ),
                };

                let (first_box, second_box) = match axis {
                    SplitAxis::Horizontal => (
                        div()
                            .h_full()
                            .min_w_0()
                            .flex_grow(ratio)
                            .flex_shrink(1.)
                            .flex_basis(px(0.))
                            .overflow_hidden()
                            .child(first_el),
                        div()
                            .h_full()
                            .min_w_0()
                            .flex_grow(1.0 - ratio)
                            .flex_shrink(1.)
                            .flex_basis(px(0.))
                            .overflow_hidden()
                            .child(second_el),
                    ),
                    SplitAxis::Vertical => (
                        div()
                            .w_full()
                            .min_h_0()
                            .flex_grow(ratio)
                            .flex_shrink(1.)
                            .flex_basis(px(0.))
                            .overflow_hidden()
                            .child(first_el),
                        div()
                            .w_full()
                            .min_h_0()
                            .flex_grow(1.0 - ratio)
                            .flex_shrink(1.)
                            .flex_basis(px(0.))
                            .overflow_hidden()
                            .child(second_el),
                    ),
                };

                let measure_id = split_id.clone();
                let measure = canvas(
                    move |bounds, _, _| {
                        split_bounds.borrow_mut().insert(measure_id.clone(), bounds);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0();

                div()
                    .relative()
                    .size_full()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .when(*axis == SplitAxis::Vertical, |d| d.flex_col())
                    .child(measure)
                    .child(first_box)
                    .child(divider)
                    .child(second_box)
                    .into_any_element()
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_leaf_pane(
        &self,
        page_id: &str,
        tab_id: &str,
        pane_id: &str,
        is_focused: bool,
        is_split: bool,
        zoomed: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let live = self.panes.get(pane_id);
        let (title, path_suffix) = self.pane_header_label(pane_id);
        let exited = live.is_some_and(|p| p.exited);
        let status_text = live.and_then(|p| p.status.clone());
        let status_kind = live.and_then(|p| p.status_kind.clone());
        let term_focused = live
            .and_then(|p| p.terminal.as_ref().ok())
            .is_some_and(|t| t.read(cx).focus_handle(cx).is_focused(window));
        let active_visual = is_focused || term_focused;
        let is_being_dragged = self.dragging_pane.as_deref() == Some(pane_id);
        let drop_zone = self
            .pane_drop_target
            .as_ref()
            .filter(|(id, _)| id == pane_id)
            .map(|(_, z)| *z);
        let group_name: SharedString = format!("pane-card-{pane_id}").into();

        let click_pane_id = pane_id.to_string();
        let pane_action = |suffix: &str, icon: IconName| {
            Button::new(SharedString::from(format!("pane-{pane_id}-{suffix}")))
                .ghost()
                .w(px(22.))
                .h(px(22.))
                .p_0()
                .text_color(theme.muted_foreground)
                .child(Icon::new(icon).size(px(13.5)))
        };

        let status_pill = status_text.or_else(|| {
            status_kind.as_deref().map(|k| match k {
                "working" => t("Working").to_string(),
                "waiting" => t("Waiting").to_string(),
                "done" => t("Done").to_string(),
                "error" => t("Error").to_string(),
                other => other.to_string(),
            })
        }).map(|label| {
            let color = match status_kind.as_deref() {
                Some("waiting") => theme.warning,
                Some("done") => theme.success,
                Some("error") => theme.danger,
                _ => theme.primary,
            };
            div()
                .flex_none()
                .px(px(7.))
                .py(px(1.5))
                .rounded_full()
                .bg(color.opacity(0.11))
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .child(label)
        });

        let split_r_id = pane_id.to_string();
        let split_d_id = pane_id.to_string();
        let float_id = pane_id.to_string();
        let zoom_id = pane_id.to_string();
        let restart_id = pane_id.to_string();
        let close_id = pane_id.to_string();

        // Rex-style clean card header: subtle muted action icons on top-right,
        // brightening gently on hover.
        let actions_bar = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.))
            .opacity(if exited { 0.85 } else if active_visual { 0.58 } else { 0.42 })
            .group_hover(group_name.clone(), |d| d.opacity(0.95))
            .when(exited, |bar| {
                bar.child(
                    pane_action("restart", IconName::RotateCw)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.restart_pane(&restart_id, window, cx);
                        }))
                        .app_tooltip(t("Restart shell")),
                )
            })
            .child(
                pane_action("split-r", IconName::Columns2)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.split_specific_pane(&split_r_id, SplitAxis::Horizontal, window, cx);
                    }))
                    .app_tooltip(t("Split Right (⌘D)")),
            )
            .child(
                pane_action("split-d", IconName::Rows2)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.split_specific_pane(&split_d_id, SplitAxis::Vertical, window, cx);
                    }))
                    .app_tooltip(t("Split Down (⇧⌘D)")),
            )
            .when(is_split && !zoomed, |bar| {
                bar.child(
                    pane_action("float", IconName::PictureInPicture2)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.float_pane(&float_id, window, cx);
                        }))
                        .app_tooltip(t("Float Pane")),
                )
            })
            .when(is_split || zoomed, |bar| {
                bar.child(
                    pane_action(
                        "zoom",
                        if zoomed {
                            IconName::Minimize
                        } else {
                            IconName::Maximize
                        },
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.toggle_zoom_specific_pane(&zoom_id, window, cx);
                    }))
                    .app_tooltip(if zoomed {
                        t("Restore Pane (⇧⌘↩)")
                    } else {
                        t("Zoom Pane (⇧⌘↩)")
                    }),
                )
            })
            .child(
                pane_action("close", IconName::X)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_pane(&close_id, window, cx);
                    }))
                    .app_tooltip(t("Close Pane (⌘W)")),
            );

        let glyph = self.render_pane_glyph(pane_id, px(15.), cx);
        let header_font_size = (theme.font_size * 0.93).clamp(px(12.), px(15.));
        let drag_payload = DraggedPane {
            page_id: page_id.to_string(),
            tab_id: tab_id.to_string(),
            pane_id: pane_id.to_string(),
            title: title.clone(),
            path_suffix: path_suffix.clone(),
            agent: self.pane_agent(pane_id),
        };
        let ws_drag = cx.entity().downgrade();
        let drag_start_pane_id = pane_id.to_string();

        // Seamless Rex-style draggable header: grab anywhere on the title area to
        // move, split, swap, or drop into another tab/page.
        let header = div()
            .h(PANE_HEADER_HEIGHT)
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .bg(theme.background)
            .child(
                div()
                    .id(SharedString::from(format!("pane-drag-handle-{pane_id}")))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_grab()
                    .on_drag(drag_payload, move |drag, _, _, cx| {
                        let _ = ws_drag.update(cx, |this, cx| {
                            this.dragging_pane = Some(drag_start_pane_id.clone());
                            cx.notify();
                        });
                        cx.new(|_| drag.clone())
                    })
                    .child(glyph)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .overflow_hidden()
                            .text_size(header_font_size)
                            .child(
                                div()
                                    .when(path_suffix.is_some(), |d| d.flex_none().max_w(px(260.)))
                                    .when(path_suffix.is_none(), |d| d.flex_1().min_w_0())
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if active_visual {
                                        theme.foreground
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(title),
                            )
                            .when_some(path_suffix, |row, path| {
                                row.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .text_color(theme.muted_foreground)
                                        .child(path),
                                )
                            }),
                    )
                    .children(status_pill)
                    .when(zoomed, |bar| {
                        bar.child(
                            div()
                                .flex_none()
                                .px(px(7.))
                                .py(px(1.5))
                                .rounded_full()
                                .bg(theme.primary.opacity(0.11))
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.primary)
                                .child(t("Zoomed")),
                        )
                    }),
            )
            .child(actions_bar);

        let body: AnyElement = match live.map(|p| &p.terminal) {
            Some(Ok(term)) => div()
                .flex_1()
                .w_full()
                .min_h_0()
                .min_w_0()
                .child(term.clone())
                .into_any_element(),
            Some(Err(err)) => div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .p_4()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(err.clone())
                .into_any_element(),
            None => div()
                .flex_1()
                .min_h_0()
                .bg(theme.background)
                .into_any_element(),
        };

        let pane_bounds = self.pane_bounds.clone();
        let measure_id = pane_id.to_string();
        let measure = canvas(
            move |bounds, _, _| {
                pane_bounds.borrow_mut().insert(measure_id.clone(), bounds);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0();

        let drop_overlay = drop_zone.map(|zone| render_pane_drop_overlay(zone, &theme));

        div()
            .id(SharedString::from(format!("terminal-pane-{pane_id}")))
            .group(group_name)
            .relative()
            .size_full()
            .min_w_0()
            .min_h_0()
            .rounded(PANE_CARD_RADIUS)
            .overflow_hidden()
            .border_1()
            .border_color(if drop_zone.is_some() {
                theme.primary.opacity(0.6)
            } else if active_visual && is_split {
                theme.foreground.opacity(0.22)
            } else {
                theme.border.opacity(0.85)
            })
            .bg(theme.background)
            .when(is_being_dragged, |d| d.opacity(0.5))
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                this.set_focused_pane(&click_pane_id, window, cx);
            }))
            .child(measure)
            .child(header)
            .child(body)
            .when_some(drop_overlay, |card, overlay| card.child(overlay))
            .into_any_element()
    }

    /// Rex-style floating pane hovering over the split canvas: smooth 120fps drag-move,
    /// multi-edge resize handles, Dock-to-split button, and Minimize to floating dock bar.
    fn render_floating_pane(
        &self,
        page_id: &str,
        tab_id: &str,
        fp: &FloatingPane,
        is_focused: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let pane_id = fp.id.as_str();
        let live = self.panes.get(pane_id);
        let (title, path_suffix) = self.pane_header_label(pane_id);
        let exited = live.is_some_and(|p| p.exited);
        let term_focused = live
            .and_then(|p| p.terminal.as_ref().ok())
            .is_some_and(|t| t.read(cx).focus_handle(cx).is_focused(window));
        let active_visual = is_focused || term_focused;
        let glyph = self.render_pane_glyph(pane_id, px(15.), cx);
        let header_font_size = (theme.font_size * 0.93).clamp(px(12.), px(15.));

        let (left, top, width, height) = if let Some(bounds) = *self.canvas_bounds.borrow() {
            (
                bounds.size.width * fp.x,
                bounds.size.height * fp.y,
                (bounds.size.width * fp.width).max(px(260.)),
                (bounds.size.height * fp.height).max(px(180.)),
            )
        } else {
            (px(260.), px(90.), px(480.), px(380.))
        };

        let click_id = pane_id.to_string();
        let dock_id = pane_id.to_string();
        let min_id = pane_id.to_string();
        let restart_id = pane_id.to_string();
        let close_id = pane_id.to_string();
        let drag_pane_id = pane_id.to_string();
        let ws_move = cx.entity().downgrade();
        let move_focus_id = pane_id.to_string();
        let pane_origin_x = self
            .canvas_bounds
            .borrow()
            .map(|b| b.origin.x + left)
            .unwrap_or(left);
        let pane_origin_y = self
            .canvas_bounds
            .borrow()
            .map(|b| b.origin.y + top)
            .unwrap_or(top);

        // Dedicated drag-to-dock pill so user can also drag a floating pane directly onto any docked pane/tab/page!
        let dock_drag_payload = DraggedPane {
            page_id: page_id.to_string(),
            tab_id: tab_id.to_string(),
            pane_id: pane_id.to_string(),
            title: title.clone(),
            path_suffix: path_suffix.clone(),
            agent: self.pane_agent(pane_id),
        };
        let ws_dock_drag = cx.entity().downgrade();
        let dock_drag_id = pane_id.to_string();

        let pane_action = |suffix: &str, icon: IconName| {
            Button::new(SharedString::from(format!("float-pane-{pane_id}-{suffix}")))
                .ghost()
                .w(px(22.))
                .h(px(22.))
                .p_0()
                .text_color(theme.muted_foreground)
                .child(Icon::new(icon).size(px(13.5)))
        };

        let header = div()
            .h(PANE_HEADER_HEIGHT)
            .flex_none()
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .bg(theme.background)
            .child(
                div()
                    .id(SharedString::from(format!("float-drag-{pane_id}")))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_grab()
                    .on_drag(
                        FloatingPaneDrag {
                            pane_id: drag_pane_id.clone(),
                            grab_offset: std::rc::Rc::new(std::cell::Cell::new(point(px(0.), px(0.)))),
                        },
                        move |drag, _, window, cx| {
                            let mouse = window.mouse_position();
                            let grab_offset =
                                point(mouse.x - pane_origin_x, mouse.y - pane_origin_y);
                            drag.grab_offset.set(grab_offset);
                            let _ = ws_move.update(cx, |this, cx| {
                                this.set_focused_pane(&move_focus_id, window, cx);
                            });
                            cx.new(|_| drag.clone())
                        },
                    )
                    .child(glyph)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .overflow_hidden()
                            .text_size(header_font_size)
                            .child(
                                div()
                                    .when(path_suffix.is_some(), |d| d.flex_none().max_w(px(220.)))
                                    .when(path_suffix.is_none(), |d| d.flex_1().min_w_0())
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(title),
                            )
                            .when_some(path_suffix, |row, path| {
                                row.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .text_color(theme.muted_foreground)
                                        .child(path),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .when(exited, |bar| {
                        bar.child(
                            pane_action("restart", IconName::RotateCw)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.restart_pane(&restart_id, window, cx);
                                }))
                                .app_tooltip(t("Restart shell")),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("float-dock-drag-{pane_id}")))
                            .rounded(px(5.))
                            .bg(theme.primary.opacity(0.14))
                            .on_drag(dock_drag_payload, move |drag, _, _, cx| {
                                let _ = ws_dock_drag.update(cx, |this, cx| {
                                    this.dragging_pane = Some(dock_drag_id.clone());
                                    cx.notify();
                                });
                                cx.new(|_| drag.clone())
                            })
                            .child(
                                Button::new(SharedString::from(format!("float-pane-{pane_id}-dock")))
                                    .ghost()
                                    .w(px(22.))
                                    .h(px(22.))
                                    .p_0()
                                    .text_color(theme.primary)
                                    .child(Icon::new(IconName::PictureInPicture2).size(px(13.5)))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.dock_floating_pane(&dock_id, window, cx);
                                    }))
                                    .app_tooltip(t("Dock Pane")),
                            ),
                    )
                    .child(
                        pane_action("min", IconName::Minus)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.set_floating_minimized(&min_id, true, window, cx);
                            }))
                            .app_tooltip(t("Minimize Floating Window")),
                    )
                    .child(
                        pane_action("close", IconName::X)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_pane(&close_id, window, cx);
                            }))
                            .app_tooltip(t("Close Pane (⌘W)")),
                    ),
            );

        let body: AnyElement = match live.map(|p| &p.terminal) {
            Some(Ok(term)) => div()
                .flex_1()
                .w_full()
                .min_h_0()
                .min_w_0()
                .child(term.clone())
                .into_any_element(),
            Some(Err(err)) => div()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .p_4()
                .text_size(TEXT)
                .text_color(theme.muted_foreground)
                .child(err.clone())
                .into_any_element(),
            None => div().flex_1().min_h_0().bg(theme.background).into_any_element(),
        };

        let r_right = FloatingPaneResize {
            pane_id: pane_id.to_string(),
            edge: FloatingResizeEdge::Right,
        };
        let r_bottom = FloatingPaneResize {
            pane_id: pane_id.to_string(),
            edge: FloatingResizeEdge::Bottom,
        };
        let r_left = FloatingPaneResize {
            pane_id: pane_id.to_string(),
            edge: FloatingResizeEdge::Left,
        };
        let r_br = FloatingPaneResize {
            pane_id: pane_id.to_string(),
            edge: FloatingResizeEdge::BottomRight,
        };
        let r_bl = FloatingPaneResize {
            pane_id: pane_id.to_string(),
            edge: FloatingResizeEdge::BottomLeft,
        };

        div()
            .id(SharedString::from(format!("floating-pane-{pane_id}")))
            .absolute()
            .left(left)
            .top(top)
            .w(width)
            .h(height)
            .rounded(PANE_CARD_RADIUS)
            .overflow_hidden()
            .border_1()
            .border_color(if active_visual {
                theme.foreground.opacity(0.24)
            } else {
                theme.border
            })
            .bg(theme.background)
            .shadow_2xl()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.set_focused_pane(&click_id, window, cx);
            }))
            .child(header)
            .child(body)
            // Right edge resize handle
            .child(
                div()
                    .id(SharedString::from(format!("float-resize-r-{pane_id}")))
                    .absolute()
                    .top(PANE_HEADER_HEIGHT)
                    .bottom(px(12.))
                    .right_0()
                    .w(px(6.))
                    .cursor(CursorStyle::ResizeLeftRight)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_drag(r_right, |drag, _, _, cx| cx.new(|_| drag.clone())),
            )
            // Left edge resize handle
            .child(
                div()
                    .id(SharedString::from(format!("float-resize-l-{pane_id}")))
                    .absolute()
                    .top(PANE_HEADER_HEIGHT)
                    .bottom(px(12.))
                    .left_0()
                    .w(px(6.))
                    .cursor(CursorStyle::ResizeLeftRight)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_drag(r_left, |drag, _, _, cx| cx.new(|_| drag.clone())),
            )
            // Bottom edge resize handle
            .child(
                div()
                    .id(SharedString::from(format!("float-resize-b-{pane_id}")))
                    .absolute()
                    .left(px(12.))
                    .right(px(12.))
                    .bottom_0()
                    .h(px(6.))
                    .cursor(CursorStyle::ResizeUpDown)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_drag(r_bottom, |drag, _, _, cx| cx.new(|_| drag.clone())),
            )
            // Bottom-right corner resize handle
            .child(
                div()
                    .id(SharedString::from(format!("float-resize-br-{pane_id}")))
                    .absolute()
                    .right_0()
                    .bottom_0()
                    .size(px(14.))
                    .cursor(CursorStyle::ResizeUpLeftDownRight)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_drag(r_br, |drag, _, _, cx| cx.new(|_| drag.clone())),
            )
            // Bottom-left corner resize handle
            .child(
                div()
                    .id(SharedString::from(format!("float-resize-bl-{pane_id}")))
                    .absolute()
                    .left_0()
                    .bottom_0()
                    .size(px(14.))
                    .cursor(CursorStyle::ResizeUpRightDownLeft)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_drag(r_bl, |drag, _, _, cx| cx.new(|_| drag.clone())),
            )
            .into_any_element()
    }

    fn render_minimized_floating_bar(
        &self,
        floating_panes: &[FloatingPane],
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let minimized: Vec<&FloatingPane> =
            floating_panes.iter().filter(|fp| fp.minimized).collect();
        if minimized.is_empty() {
            return None;
        }
        let theme = cx.theme().clone();
        let pills = minimized.into_iter().map(|fp| {
            let pid = fp.id.clone();
            let close_pid = fp.id.clone();
            let (title, _) = self.pane_header_label(&fp.id);
            let glyph = self.render_pane_glyph(&fp.id, px(14.), cx);
            div()
                .id(SharedString::from(format!("min-float-{pid}")))
                .h(px(30.))
                .max_w(px(200.))
                .pl_2p5()
                .pr_1p5()
                .rounded_full()
                .bg(theme.background.opacity(0.95))
                .border_1()
                .border_color(theme.border)
                .shadow_lg()
                .flex()
                .items_center()
                .gap_1p5()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .cursor_pointer()
                .hover(|d| d.border_color(theme.primary.opacity(0.6)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_floating_minimized(&pid, false, window, cx);
                }))
                .child(glyph)
                .child(div().min_w_0().truncate().child(title))
                .child(
                    div()
                        .id(SharedString::from(format!("min-float-close-{close_pid}")))
                        .size(px(18.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.muted_foreground)
                        .hover(|d| {
                            d.bg(theme.foreground.opacity(0.1))
                                .text_color(theme.foreground)
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.close_pane(&close_pid, window, cx);
                        }))
                        .child(Icon::new(IconName::X).size(px(11.))),
                )
        });

        Some(
            div()
                .absolute()
                .left(px(12.))
                .bottom(px(12.))
                .flex()
                .items_center()
                .gap_2()
                .children(pills)
                .into_any_element(),
        )
    }

    fn header_drag_region(id: &'static str) -> impl IntoElement {
        div()
            .id(id)
            .flex_1()
            .h_full()
            .when(cfg!(target_os = "windows"), |this| {
                this.min_w(px(32.))
                    .window_control_area(WindowControlArea::Drag)
            })
            .on_mouse_down(MouseButton::Left, |event, window, _| {
                if event.click_count == 2 {
                    if cfg!(target_os = "linux") {
                        window.zoom_window();
                    } else {
                        window.titlebar_double_click();
                    }
                } else {
                    window.start_window_move();
                }
            })
    }
}

/// Rex-style translucent rounded drop-zone highlight over a target pane card.
fn render_pane_drop_overlay(zone: PaneDropZone, theme: &gpui_kit::component::Theme) -> AnyElement {
    let highlight = div()
        .rounded(px(8.))
        .bg(theme.primary.opacity(0.14))
        .border_2()
        .border_color(theme.primary.opacity(0.75))
        .flex()
        .items_center()
        .justify_center();

    let inner = match zone {
        PaneDropZone::Left => div()
            .size_full()
            .p(px(6.))
            .flex()
            .child(highlight.w(relative(0.5)).h_full()),
        PaneDropZone::Right => div()
            .size_full()
            .p(px(6.))
            .flex()
            .justify_end()
            .child(highlight.w(relative(0.5)).h_full()),
        PaneDropZone::Top => div()
            .size_full()
            .p(px(6.))
            .flex()
            .flex_col()
            .child(highlight.w_full().h(relative(0.5))),
        PaneDropZone::Bottom => div()
            .size_full()
            .p(px(6.))
            .flex()
            .flex_col()
            .justify_end()
            .child(highlight.w_full().h(relative(0.5))),
        PaneDropZone::Center => div()
            .size_full()
            .p(px(6.))
            .child(
                highlight.size_full().child(
                    div()
                        .px_3()
                        .py_1()
                        .rounded_full()
                        .bg(theme.background.opacity(0.92))
                        .border_1()
                        .border_color(theme.primary.opacity(0.5))
                        .shadow_sm()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.primary)
                        .child(t("Swap")),
                ),
            ),
    };

    div()
        .absolute()
        .inset_0()
        .child(inner)
        .into_any_element()
}
