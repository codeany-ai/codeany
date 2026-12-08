//! Native GPUI renderers for declarative ` ```codeany-ui ` inline cards:
//! - Secret collector (`secret`) — masked inputs saved locally to `.env`, never echoed to chat
//! - Horizontal swipe/paged cards (`carousel`) — Grok Bot / social reply cards with copy & actions
//! - Lightweight structured form (`form`) — text, textarea, password, number, select, toggle
//! - Interactive sortable table (`table`) — column sorting + one-click CSV/Markdown copy
//! - Structured choice card (`choice`) — delegates to `render_choice_card`

use std::collections::HashMap;
use std::path::PathBuf;

use codeany_core::ui_cards::{
    CarouselCardData, CarouselCardItem, ChartCardData, FormCardData, FormFieldKind, MapCardData,
    SavedSecretsInfo, SecretCardData, TableCardData, UiCard, WidgetCardData, format_form_answer,
    format_secret_saved_reply, render_chart_svg, render_map_svg, render_svg_to_cached_png,
    resolve_secret_env_path, save_secrets_to_env_file, table_to_csv, table_to_markdown,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, Theme,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::i18n::{t, tf};
use crate::style::{
    AppButtonStyle as _, layout,
    size::{ICON, TEXT},
};

use super::{AgentPanel, AgentPanelEvent};

const SMALL: Rems = rems(0.85);
const TINY: Rems = rems(0.78);

/// Unique key identifying one inline UI card inside a thread:
/// `(thread_id, item_ix, card_ix)`.
pub(super) type UiCardKey = (u64, usize, usize);

#[derive(Default)]
pub(super) struct SecretCardState {
    pub inputs: HashMap<String, Entity<InputState>>,
    pub _subscriptions: Vec<Subscription>,
    pub saved: Option<SavedSecretsInfo>,
    pub error: Option<String>,
}

#[derive(Default)]
pub(super) struct FormCardState {
    pub inputs: HashMap<String, Entity<InputState>>,
    pub selects: HashMap<String, String>,
    pub toggles: HashMap<String, bool>,
    pub _subscriptions: Vec<Subscription>,
    pub submitted_summary: Option<String>,
    pub error: Option<String>,
}

#[derive(Default)]
pub(super) struct CarouselCardState {
    /// Index of the first visible item in the horizontal viewport.
    pub offset: usize,
    /// Index of the item whose copy button was most recently clicked.
    pub copied_item: Option<usize>,
}

#[derive(Default)]
pub(super) struct TableCardState {
    /// `(column_index, ascending)`
    pub sort: Option<(usize, bool)>,
    /// `"csv"` or `"md"` while showing copy confirmation.
    pub copied: Option<&'static str>,
}

/// Consolidated per-panel state store for all `codeany-ui` inline cards.
#[derive(Default)]
pub(super) struct UiCardsStore {
    pub secrets: HashMap<UiCardKey, SecretCardState>,
    pub forms: HashMap<UiCardKey, FormCardState>,
    pub carousels: HashMap<UiCardKey, CarouselCardState>,
    pub tables: HashMap<UiCardKey, TableCardState>,
    pub copied_widgets: HashMap<UiCardKey, bool>,
}

impl AgentPanel {
    fn bump_ui_card_rev(&mut self, cx: &mut Context<Self>) {
        self.ui_card_rev = self.ui_card_rev.wrapping_add(1);
        cx.notify();
    }

    pub(super) fn render_ui_card(
        &self,
        thread_id: u64,
        item_ix: usize,
        card_ix: usize,
        card: &UiCard,
        can_interact: bool,
        next_user_text: Option<&str>,
        machine: Option<&str>,
        workspace: Option<&PathBuf>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key: UiCardKey = (thread_id, item_ix, card_ix);
        match card {
            UiCard::Choice(choice) => {
                if let Some(choice_data) = choice.to_choice_card_data() {
                    let mut col = div().w_full().min_w_0().flex().flex_col();
                    if !choice_data.prefix_markdown.is_empty() {
                        col = col.child(
                            div()
                                .mt(layout::SPACE_2)
                                .text_size(TEXT)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(cx.theme().foreground)
                                .child(choice_data.prefix_markdown.clone()),
                        );
                    }
                    col.child(self.render_choice_card(
                        thread_id,
                        item_ix * 32 + card_ix,
                        &choice_data,
                        can_interact,
                        next_user_text,
                        cx,
                    ))
                    .into_any_element()
                } else {
                    div().into_any_element()
                }
            }
            UiCard::Secret(secret) => self.render_secret_card(
                key,
                secret,
                can_interact,
                machine,
                workspace,
                window,
                cx,
            ),
            UiCard::Carousel(carousel) => {
                self.render_carousel_card(key, carousel, can_interact, cx)
            }
            UiCard::Form(form) => {
                self.render_form_card(key, form, can_interact, window, cx)
            }
            UiCard::Table(table) => self.render_table_card(key, table, cx),
            UiCard::Chart(chart) => self.render_chart_card(key, chart, cx),
            UiCard::Map(map) => self.render_map_card(key, map, cx),
            UiCard::Widget(widget) => self.render_widget_card(key, widget, cx),
        }
    }

    // -------------------------------------------------------------------------
    // Secret / API Key Collection Card
    // -------------------------------------------------------------------------

    fn ensure_secret_inputs(
        &self,
        key: UiCardKey,
        card: &SecretCardData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut store = self.ui_cards_state.borrow_mut();
        let entry = store.secrets.entry(key).or_default();
        for field in &card.fields {
            if entry.inputs.contains_key(&field.key) {
                continue;
            }
            let placeholder = if field.placeholder.trim().is_empty() {
                t("Enter value…").to_string()
            } else {
                field.placeholder.clone()
            };
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(true)
            });
            let sub = cx.subscribe(&input, move |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let cleared_error = this
                        .ui_cards_state
                        .borrow_mut()
                        .secrets
                        .get_mut(&key)
                        .and_then(|st| st.error.take())
                        .is_some();
                    if cleared_error {
                        this.bump_ui_card_rev(cx);
                    }
                }
            });
            entry.inputs.insert(field.key.clone(), input);
            entry._subscriptions.push(sub);
        }
    }

    fn submit_secret_card(
        &mut self,
        key: UiCardKey,
        card: &SecretCardData,
        workspace: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread_id = key.0;
        let mut entries: Vec<(String, String)> = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        let input_entities: Vec<Entity<InputState>> = {
            let store = self.ui_cards_state.borrow();
            let Some(state) = store.secrets.get(&key) else {
                return;
            };
            if state.saved.is_some() {
                return;
            }
            let mut list = Vec::new();
            for field in &card.fields {
                let val = state
                    .inputs
                    .get(&field.key)
                    .map(|e| {
                        list.push(e.clone());
                        e.read(cx).value().trim().to_string()
                    })
                    .unwrap_or_default();
                if field.required && val.is_empty() {
                    missing.push(field.key.clone());
                }
                if !val.is_empty() {
                    entries.push((field.key.clone(), val));
                }
            }
            list
        };

        if !missing.is_empty() {
            if let Some(st) = self.ui_cards_state.borrow_mut().secrets.get_mut(&key) {
                st.error = Some(format!("Missing required fields: {}", missing.join(", ")));
            }
            self.bump_ui_card_rev(cx);
            return;
        }

        match save_secrets_to_env_file(
            workspace.as_deref(),
            card.target_env_file.as_deref(),
            &entries,
        ) {
            Ok(info) => {
                // Immediately scrub plaintext secret values from UI inputs.
                for input in input_entities {
                    input.update(cx, |state, cx| state.set_value("", window, cx));
                }
                let reply = format_secret_saved_reply(&info);
                if let Some(st) = self.ui_cards_state.borrow_mut().secrets.get_mut(&key) {
                    st.error = None;
                    st.saved = Some(info);
                }
                self.ui_card_rev = self.ui_card_rev.wrapping_add(1);
                self.resume_thread_after_card(thread_id, reply, cx);
            }
            Err(err) => {
                if let Some(st) = self.ui_cards_state.borrow_mut().secrets.get_mut(&key) {
                    st.error = Some(err.to_string());
                }
                self.bump_ui_card_rev(cx);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_secret_card(
        &self,
        key: UiCardKey,
        card: &SecretCardData,
        can_interact: bool,
        machine: Option<&str>,
        workspace: Option<&PathBuf>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(win) = window
            && can_interact
        {
            self.ensure_secret_inputs(key, card, win, cx);
        }

        let theme = cx.theme().clone();
        // Remote threads save locally to ~/.codeany/secrets.env to avoid writing to an unknown local workspace.
        let effective_ws = if machine.is_none() {
            workspace.cloned()
        } else {
            None
        };
        let target_display = resolve_secret_env_path(
            effective_ws.as_deref(),
            card.target_env_file.as_deref(),
        )
        .map(|(_, disp)| disp)
        .unwrap_or_else(|_| ".env".to_string());

        let (saved, error, inputs_snapshot) = {
            let store = self.ui_cards_state.borrow();
            match store.secrets.get(&key) {
                Some(st) => (st.saved.clone(), st.error.clone(), st.inputs.clone()),
                None => (None, None, HashMap::new()),
            }
        };

        let interactive = can_interact && saved.is_none();
        let all_required_filled = card.fields.iter().all(|f| {
            !f.required
                || inputs_snapshot
                    .get(&f.key)
                    .is_some_and(|e| !e.read(cx).value().trim().is_empty())
        });

        let heading = if card.title.trim().is_empty() {
            t("Secrets").to_string()
        } else {
            card.title.clone()
        };

        let mut container = div()
            .w_full()
            .min_w_0()
            .mt(layout::SPACE_2)
            .p(layout::SPACE_3)
            .rounded_xl()
            .border_1()
            .border_color(if saved.is_some() {
                theme.success.opacity(0.45)
            } else {
                theme.border
            })
            .bg(theme.secondary.opacity(0.32))
            .flex()
            .flex_col()
            .gap(layout::SPACE_3);

        // Header
        container = container.child(
            div()
                .flex()
                .items_start()
                .justify_between()
                .gap(layout::SPACE_2)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(layout::SPACE_2)
                                .child(
                                    Icon::new(IconName::Lock)
                                        .size(ICON)
                                        .text_color(if saved.is_some() {
                                            theme.success
                                        } else {
                                            theme.primary
                                        }),
                                )
                                .child(
                                    div()
                                        .text_size(TEXT)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(heading),
                                ),
                        )
                        .when(!card.description.trim().is_empty(), |col| {
                            col.child(
                                div()
                                    .text_size(SMALL)
                                    .text_color(theme.muted_foreground)
                                    .child(card.description.clone()),
                            )
                        }),
                ),
        );

        // Privacy notice banner
        container = container.child(
            div()
                .px(layout::SPACE_2)
                .py(px(6.))
                .rounded_lg()
                .bg(theme.success.opacity(0.08))
                .border_1()
                .border_color(theme.success.opacity(0.22))
                .flex()
                .items_center()
                .gap(layout::SPACE_2)
                .text_size(SMALL)
                .text_color(theme.muted_foreground)
                .child(
                    Icon::new(IconName::ShieldCheck)
                        .size(px(14.))
                        .text_color(theme.success),
                )
                .child(t("Saved locally, never sent into chat history")),
        );

        if let Some(info) = saved {
            container = container.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .child(
                        Icon::new(IconName::CircleCheck)
                            .size(ICON)
                            .text_color(theme.success),
                    )
                    .child(
                        div()
                            .text_size(TEXT)
                            .text_color(theme.success)
                            .child(tf("Saved to {path}", &[("path", info.display_path.clone())])),
                    )
                    .children(info.saved_keys.into_iter().map(|k| {
                        div()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded_md()
                            .bg(theme.secondary)
                            .text_size(TINY)
                            .text_color(theme.muted_foreground)
                            .child(k)
                    })),
            );
            return container.into_any_element();
        }

        // Fields
        let mut fields_col = div().w_full().min_w_0().flex().flex_col().gap(layout::SPACE_2);
        for field in &card.fields {
            let label = if field.label.trim().is_empty() {
                field.key.clone()
            } else {
                field.label.clone()
            };
            let mut field_box = div().w_full().min_w_0().flex().flex_col().gap(px(4.)).child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(layout::SPACE_2)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_size(SMALL)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(label)
                            .when(field.required, |row| {
                                row.child(div().text_color(theme.danger).child("*"))
                            }),
                    )
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded_md()
                            .bg(theme.background.opacity(0.8))
                            .text_size(TINY)
                            .text_color(theme.muted_foreground)
                            .child(field.key.clone()),
                    ),
            );
            if let Some(input) = inputs_snapshot.get(&field.key) {
                field_box = field_box.child(
                    Input::new(input)
                        .mask_toggle()
                        .disabled(!interactive)
                        .text_size(TEXT),
                );
            }
            if !field.hint.trim().is_empty() {
                field_box = field_box.child(
                    div()
                        .text_size(TINY)
                        .text_color(theme.muted_foreground)
                        .child(field.hint.clone()),
                );
            }
            fields_col = fields_col.child(field_box);
        }
        container = container.child(fields_col);

        if let Some(err) = error {
            container = container.child(
                div()
                    .text_size(SMALL)
                    .text_color(theme.danger)
                    .child(err),
            );
        }

        // Footer
        let card_submit = card.clone();
        let ws_submit = effective_ws;
        let btn_id = key.1 * 64 + key.2;
        container = container.child(
            div()
                .pt(layout::SPACE_2)
                .border_t_1()
                .border_color(theme.border.opacity(0.6))
                .flex()
                .items_center()
                .justify_between()
                .gap(layout::SPACE_2)
                .child(
                    div()
                        .text_size(TINY)
                        .text_color(theme.muted_foreground)
                        .child(tf("Target file: {path}", &[("path", target_display)])),
                )
                .when(interactive, |row| {
                    row.child(
                        Button::new(("secret-save", btn_id))
                            .small()
                            .primary()
                            .disabled(!all_required_filled)
                            .app_icon(IconName::Lock)
                            .app_label(t("Save securely"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.submit_secret_card(
                                    key,
                                    &card_submit,
                                    ws_submit.clone(),
                                    window,
                                    cx,
                                );
                            })),
                    )
                }),
        );

        container.into_any_element()
    }

    // -------------------------------------------------------------------------
    // Horizontal Swipe / Paged Carousel Card (Grok Bot Style)
    // -------------------------------------------------------------------------

    fn step_carousel(
        &mut self,
        key: UiCardKey,
        delta: isize,
        total: usize,
        page_size: usize,
        cx: &mut Context<Self>,
    ) {
        let max_offset = total.saturating_sub(page_size);
        {
            let mut store = self.ui_cards_state.borrow_mut();
            let state = store.carousels.entry(key).or_default();
            let next = (state.offset as isize + delta).clamp(0, max_offset as isize) as usize;
            state.offset = next;
        }
        self.bump_ui_card_rev(cx);
    }

    fn copy_carousel_item(
        &mut self,
        key: UiCardKey,
        item_ix: usize,
        text: String,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        {
            let mut store = self.ui_cards_state.borrow_mut();
            let state = store.carousels.entry(key).or_default();
            state.copied_item = Some(item_ix);
        }
        self.bump_ui_card_rev(cx);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1400))
                .await;
            this.update(cx, |this, cx| {
                let mut changed = false;
                if let Some(st) = this.ui_cards_state.borrow_mut().carousels.get_mut(&key)
                    && st.copied_item == Some(item_ix)
                {
                    st.copied_item = None;
                    changed = true;
                }
                if changed {
                    this.bump_ui_card_rev(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn render_carousel_card(
        &self,
        key: UiCardKey,
        card: &CarouselCardData,
        can_interact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let total = card.items.len();
        if total == 0 {
            return div().into_any_element();
        }
        let page_size = if total == 1 { 1 } else { 2 };
        let (offset, copied_item) = {
            let store = self.ui_cards_state.borrow();
            store
                .carousels
                .get(&key)
                .map(|s| (s.offset.min(total.saturating_sub(page_size)), s.copied_item))
                .unwrap_or((0, None))
        };
        let end = (offset + page_size).min(total);
        let can_prev = offset > 0;
        let can_next = end < total;
        let nav_id = key.1 * 64 + key.2;

        let mut wrapper = div()
            .w_full()
            .min_w_0()
            .mt(layout::SPACE_2)
            .flex()
            .flex_col()
            .gap(layout::SPACE_2);

        // Header bar when title/subtitle exists or there are more cards than fit one viewport.
        if !card.title.trim().is_empty() || !card.subtitle.trim().is_empty() || total > page_size {
            let range_label = if page_size > 1 && end > offset + 1 {
                format!("{}–{} / {}", offset + 1, end, total)
            } else {
                format!("{} / {}", offset + 1, total)
            };
            wrapper = wrapper.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(layout::SPACE_2)
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_baseline()
                            .gap(layout::SPACE_2)
                            .when(!card.title.trim().is_empty(), |row| {
                                row.child(
                                    div()
                                        .text_size(TEXT)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(card.title.clone()),
                                )
                            })
                            .when(!card.subtitle.trim().is_empty(), |row| {
                                row.child(
                                    div()
                                        .text_size(SMALL)
                                        .text_color(theme.muted_foreground)
                                        .child(card.subtitle.clone()),
                                )
                            }),
                    )
                    .when(total > page_size, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(layout::SPACE_1)
                                .child(
                                    div()
                                        .pr(layout::SPACE_1)
                                        .text_size(TINY)
                                        .text_color(theme.muted_foreground)
                                        .child(range_label),
                                )
                                .child(
                                    Button::new(("carousel-prev", nav_id))
                                        .small()
                                        .outline()
                                        .disabled(!can_prev)
                                        .app_icon(IconName::ChevronLeft)
                                        .tooltip(t("Previous"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.step_carousel(key, -1, total, page_size, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("carousel-next", nav_id))
                                        .small()
                                        .outline()
                                        .disabled(!can_next)
                                        .app_icon(IconName::ChevronRight)
                                        .tooltip(t("Next"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.step_carousel(key, 1, total, page_size, cx);
                                        })),
                                ),
                        )
                    }),
            );
        }

        // Card viewport (side-by-side 2 cards like Grok Bot screenshot, or 1 full-width card).
        let mut viewport = div()
            .w_full()
            .min_w_0()
            .flex()
            .items_stretch()
            .gap(layout::SPACE_3);

        for item_ix in offset..end {
            if let Some(item) = card.items.get(item_ix) {
                viewport = viewport.child(self.render_carousel_tile(
                    key,
                    item_ix,
                    item,
                    copied_item == Some(item_ix),
                    can_interact,
                    &theme,
                    cx,
                ));
            }
        }
        wrapper = wrapper.child(viewport);

        // Subtle pagination dots when there are multiple positions.
        if total > page_size {
            let positions = total - page_size + 1;
            let mut dots = div()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.));
            for pos in 0..positions {
                let active = pos == offset;
                dots = dots.child(
                    div()
                        .id(("carousel-dot", nav_id * 64 + pos))
                        .h(px(6.))
                        .w(if active { px(18.) } else { px(6.) })
                        .rounded_full()
                        .bg(if active {
                            theme.primary
                        } else {
                            theme.muted_foreground.opacity(0.3)
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            {
                                let mut store = this.ui_cards_state.borrow_mut();
                                store.carousels.entry(key).or_default().offset = pos;
                            }
                            this.bump_ui_card_rev(cx);
                        })),
                );
            }
            wrapper = wrapper.child(dots);
        }

        wrapper.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_carousel_tile(
        &self,
        key: UiCardKey,
        item_ix: usize,
        item: &CarouselCardItem,
        is_copied: bool,
        can_interact: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tile_id = (key.1 * 64 + key.2) * 64 + item_ix;
        let has_author = !item.author_name.trim().is_empty() || !item.author_handle.trim().is_empty();
        let copy_text = item.effective_copy_text().map(str::to_string);

        let mut tile = div()
            .flex_1()
            .min_w_0()
            .p(layout::SPACE_3)
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .flex()
            .flex_col()
            .gap(layout::SPACE_2);

        // Author header
        if has_author {
            let initials = author_initials(&item.author_name, &item.author_handle);
            let mut header = div()
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .justify_between()
                .gap(layout::SPACE_2)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_2)
                        .child(
                            div()
                                .flex_none()
                                .size(px(28.))
                                .rounded_full()
                                .bg(theme.primary.opacity(0.14))
                                .text_size(TINY)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.primary)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(initials),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(4.))
                                .when(!item.author_name.trim().is_empty(), |row| {
                                    row.child(
                                        div()
                                            .text_size(TEXT)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.foreground)
                                            .child(item.author_name.clone()),
                                    )
                                })
                                .when(item.verified, |row| {
                                    row.child(
                                        Icon::new(IconName::CircleCheck)
                                            .size(px(13.))
                                            .text_color(theme.primary),
                                    )
                                })
                                .when(!item.author_handle.trim().is_empty(), |row| {
                                    row.child(
                                        div()
                                            .text_size(SMALL)
                                            .text_color(theme.muted_foreground)
                                            .child(item.author_handle.clone()),
                                    )
                                })
                                .when(!item.timestamp.trim().is_empty(), |row| {
                                    row.child(
                                        div()
                                            .text_size(SMALL)
                                            .text_color(theme.muted_foreground)
                                            .child(format!("· {}", item.timestamp)),
                                    )
                                }),
                        ),
                );

            // Top-right copy button when there's no nested reply block (if there IS a reply,
            // the copy button sits on the reply header just like Grok Bot's UI).
            if item.reply.is_none()
                && let Some(text_to_copy) = copy_text.clone()
            {
                header = header.child(
                    Button::new(("carousel-copy-top", tile_id))
                        .small()
                        .ghost()
                        .app_icon(if is_copied { IconName::Check } else { IconName::Copy })
                        .tooltip(if is_copied { t("Copied") } else { t("Copy") })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.copy_carousel_item(key, item_ix, text_to_copy.clone(), cx);
                        })),
                );
            }
            tile = tile.child(header);
        }

        // Main post body (with left thread connector line when followed by a reply).
        let mut main_body = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(6.));
        if !item.badge.trim().is_empty() {
            main_body = main_body.child(
                div().flex().child(
                    div()
                        .px(px(6.))
                        .py(px(1.))
                        .rounded_md()
                        .bg(theme.secondary)
                        .text_size(TINY)
                        .text_color(theme.muted_foreground)
                        .child(item.badge.clone()),
                ),
            );
        }
        if !item.title.trim().is_empty() {
            main_body = main_body.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(TEXT)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(item.title.clone()),
            );
        }
        if !item.body.trim().is_empty() {
            main_body = main_body.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(TEXT)
                    .line_height(relative(1.55))
                    .text_color(theme.foreground)
                    .child(crate::style::markdown(("carousel-body", tile_id), item.body.clone(), cx).selectable(true)),
            );
        }
        if let Some(ref url) = item.url
            && !url.trim().is_empty()
        {
            let open_url = url.clone();
            main_body = main_body.child(
                div()
                    .id(("carousel-url", tile_id))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .text_size(SMALL)
                    .text_color(theme.primary)
                    .cursor_pointer()
                    .hover(|h| h.underline())
                    .child(url.clone())
                    .on_click(move |_, _, cx| cx.open_url(&open_url)),
            );
        }

        if item.reply.is_some() && has_author {
            // Left vertical thread rail aligned beneath the 28px avatar.
            tile = tile.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_stretch()
                    .gap(layout::SPACE_2)
                    .child(
                        div()
                            .flex_none()
                            .w(px(28.))
                            .flex()
                            .justify_center()
                            .child(div().w(px(2.)).h_full().rounded_full().bg(theme.border)),
                    )
                    .child(div().flex_1().min_w_0().pb(layout::SPACE_1).child(main_body)),
            );
        } else {
            tile = tile.child(main_body);
        }

        // Threaded reply block (Grok Bot style)
        if let Some(ref reply) = item.reply {
            let reply_heading = if !reply.label.trim().is_empty() {
                reply.label.clone()
            } else if !reply.author_name.trim().is_empty() {
                reply.author_name.clone()
            } else {
                t("Reply").to_string()
            };
            let reply_initials = author_initials(&reply.author_name, &reply.author_handle);
            let copy_reply = copy_text.unwrap_or_else(|| reply.body.clone());

            tile = tile.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(layout::SPACE_2)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(layout::SPACE_2)
                                    .child(
                                        div()
                                            .flex_none()
                                            .size(px(24.))
                                            .rounded_full()
                                            .bg(theme.secondary)
                                            .text_size(TINY)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(reply_initials),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(SMALL)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.muted_foreground)
                                            .child(reply_heading),
                                    ),
                            )
                            .child(
                                Button::new(("carousel-copy-reply", tile_id))
                                    .small()
                                    .ghost()
                                    .app_icon(if is_copied { IconName::Check } else { IconName::Copy })
                                    .tooltip(if is_copied { t("Copied") } else { t("Copy") })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_carousel_item(key, item_ix, copy_reply.clone(), cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .pl(px(32.))
                            .text_size(TEXT)
                            .line_height(relative(1.55))
                            .text_color(theme.foreground)
                            .child(crate::style::markdown(("carousel-reply", tile_id), reply.body.clone(), cx).selectable(true)),
                    ),
            );
        }

        // Optional action buttons
        if !item.actions.is_empty() {
            let thread_id = key.0;
            let mut actions_row = div()
                .pt(layout::SPACE_1)
                .flex()
                .flex_wrap()
                .items_center()
                .gap(layout::SPACE_2);
            for (act_ix, act) in item.actions.iter().enumerate() {
                let url = act.url.clone();
                let reply_prompt = act.reply.clone();
                let enabled = url.is_some() || (reply_prompt.is_some() && can_interact);
                actions_row = actions_row.child(
                    Button::new(("carousel-act", tile_id * 16 + act_ix))
                        .small()
                        .outline()
                        .disabled(!enabled)
                        .app_label(act.label.clone())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(ref u) = url {
                                cx.open_url(u);
                            } else if let Some(ref p) = reply_prompt {
                                this.resume_thread_after_card(thread_id, p.clone(), cx);
                            }
                        })),
                );
            }
            tile = tile.child(actions_row);
        }

        tile.into_any_element()
    }

    // -------------------------------------------------------------------------
    // Lightweight Structured Form Card
    // -------------------------------------------------------------------------

    fn ensure_form_state(
        &self,
        key: UiCardKey,
        form: &FormCardData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut store = self.ui_cards_state.borrow_mut();
        let entry = store.forms.entry(key).or_default();
        for field in &form.fields {
            match field.kind {
                FormFieldKind::Select => {
                    entry.selects.entry(field.name.clone()).or_insert_with(|| {
                        if !field.default.trim().is_empty() {
                            field.default.clone()
                        } else {
                            String::new()
                        }
                    });
                }
                FormFieldKind::Toggle => {
                    entry.toggles.entry(field.name.clone()).or_insert_with(|| {
                        matches!(
                            field.default.to_ascii_lowercase().as_str(),
                            "true" | "1" | "yes" | "on"
                        )
                    });
                }
                FormFieldKind::Text
                | FormFieldKind::Textarea
                | FormFieldKind::Password
                | FormFieldKind::Number => {
                    if entry.inputs.contains_key(&field.name) {
                        continue;
                    }
                    let placeholder = if field.placeholder.trim().is_empty() {
                        t("Enter value…").to_string()
                    } else {
                        field.placeholder.clone()
                    };
                    let masked = matches!(field.kind, FormFieldKind::Password);
                    let default_val = field.default.clone();
                    let input = cx.new(|cx| {
                        let mut st = InputState::new(window, cx)
                            .placeholder(placeholder)
                            .masked(masked);
                        if !default_val.is_empty() {
                            st.set_value(default_val, window, cx);
                        }
                        st
                    });
                    let form_for_enter = form.clone();
                    let sub = cx.subscribe(&input, move |this: &mut Self, _, event: &InputEvent, cx| {
                        match event {
                            InputEvent::Change => {
                                let cleared_error = this
                                    .ui_cards_state
                                    .borrow_mut()
                                    .forms
                                    .get_mut(&key)
                                    .and_then(|st| st.error.take())
                                    .is_some();
                                if cleared_error {
                                    this.bump_ui_card_rev(cx);
                                }
                            }
                            InputEvent::PressEnter { .. } => {
                                this.submit_form_card(key, &form_for_enter, cx);
                            }
                            _ => {}
                        }
                    });
                    entry.inputs.insert(field.name.clone(), input);
                    entry._subscriptions.push(sub);
                }
            }
        }
    }

    fn submit_form_card(&mut self, key: UiCardKey, form: &FormCardData, cx: &mut Context<Self>) {
        let thread_id = key.0;
        let (values, toggles) = {
            let store = self.ui_cards_state.borrow();
            let Some(st) = store.forms.get(&key) else {
                return;
            };
            if st.submitted_summary.is_some() {
                return;
            }
            let mut vals: HashMap<String, String> = st.selects.clone();
            for (name, input) in &st.inputs {
                vals.insert(name.clone(), input.read(cx).value().to_string());
            }
            (vals, st.toggles.clone())
        };

        let Some(reply) = format_form_answer(form, &values, &toggles) else {
            if let Some(st) = self.ui_cards_state.borrow_mut().forms.get_mut(&key) {
                st.error = Some("Please complete all required fields.".to_string());
            }
            self.bump_ui_card_rev(cx);
            return;
        };

        if let Some(st) = self.ui_cards_state.borrow_mut().forms.get_mut(&key) {
            st.error = None;
            st.submitted_summary = Some(reply.clone());
        }
        self.ui_card_rev = self.ui_card_rev.wrapping_add(1);
        self.resume_thread_after_card(thread_id, reply, cx);
    }

    fn render_form_card(
        &self,
        key: UiCardKey,
        form: &FormCardData,
        can_interact: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(win) = window
            && can_interact
        {
            self.ensure_form_state(key, form, win, cx);
        }

        let theme = cx.theme().clone();
        let (submitted, error, inputs_snap, selects_snap, toggles_snap) = {
            let store = self.ui_cards_state.borrow();
            match store.forms.get(&key) {
                Some(st) => (
                    st.submitted_summary.clone(),
                    st.error.clone(),
                    st.inputs.clone(),
                    st.selects.clone(),
                    st.toggles.clone(),
                ),
                None => (None, None, HashMap::new(), HashMap::new(), HashMap::new()),
            }
        };
        let interactive = can_interact && submitted.is_none();

        let all_required_filled = form.fields.iter().all(|f| {
            if !f.required {
                return true;
            }
            match f.kind {
                FormFieldKind::Toggle => true,
                FormFieldKind::Select => selects_snap
                    .get(&f.name)
                    .is_some_and(|v| !v.trim().is_empty()),
                _ => inputs_snap
                    .get(&f.name)
                    .is_some_and(|e| !e.read(cx).value().trim().is_empty()),
            }
        });

        let mut container = div()
            .w_full()
            .min_w_0()
            .mt(layout::SPACE_2)
            .p(layout::SPACE_3)
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.32))
            .flex()
            .flex_col()
            .gap(layout::SPACE_3);

        if !form.title.trim().is_empty() || !form.description.trim().is_empty() {
            container = container.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .when(!form.title.trim().is_empty(), |col| {
                        col.child(
                            div()
                                .text_size(TEXT)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(form.title.clone()),
                        )
                    })
                    .when(!form.description.trim().is_empty(), |col| {
                        col.child(
                            div()
                                .text_size(SMALL)
                                .text_color(theme.muted_foreground)
                                .child(form.description.clone()),
                        )
                    }),
            );
        }

        let card_base_id = (key.1 * 64 + key.2) * 128;
        let mut fields_col = div().w_full().min_w_0().flex().flex_col().gap(layout::SPACE_3);
        for (f_ix, field) in form.fields.iter().enumerate() {
            let label = if field.label.trim().is_empty() {
                field.name.clone()
            } else {
                field.label.clone()
            };
            let mut field_box = div().w_full().min_w_0().flex().flex_col().gap(px(4.));

            match field.kind {
                FormFieldKind::Toggle => {
                    let on = toggles_snap.get(&field.name).copied().unwrap_or(false);
                    let fname = field.name.clone();
                    field_box = field_box.child(
                        div()
                            .id(("form-toggle", card_base_id + f_ix))
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(layout::SPACE_2)
                            .when(interactive, |el| {
                                el.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                                    {
                                        let mut store = this.ui_cards_state.borrow_mut();
                                        let st = store.forms.entry(key).or_default();
                                        let cur = st.toggles.get(&fname).copied().unwrap_or(false);
                                        st.toggles.insert(fname.clone(), !cur);
                                    }
                                    this.bump_ui_card_rev(cx);
                                }))
                            })
                            .child(
                                div()
                                    .text_size(SMALL)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(label),
                            )
                            .child(
                                div()
                                    .px(px(10.))
                                    .py(px(3.))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(if on { theme.primary } else { theme.border })
                                    .bg(if on {
                                        theme.primary.opacity(0.16)
                                    } else {
                                        theme.background
                                    })
                                    .text_size(TINY)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if on {
                                        theme.primary
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(if on { t("On") } else { t("Off") }),
                            ),
                    );
                }
                FormFieldKind::Select => {
                    field_box = field_box.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_size(SMALL)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(label)
                            .when(field.required, |row| {
                                row.child(div().text_color(theme.danger).child("*"))
                            }),
                    );
                    let selected = selects_snap.get(&field.name).cloned().unwrap_or_default();
                    let mut pills = div().flex().flex_wrap().gap(px(6.));
                    for (opt_ix, opt) in field.options.iter().enumerate() {
                        let is_sel = selected == *opt;
                        let fname = field.name.clone();
                        let val = opt.clone();
                        pills = pills.child(
                            div()
                                .id(("form-opt", card_base_id + f_ix * 16 + opt_ix))
                                .px(px(10.))
                                .py(px(5.))
                                .rounded_lg()
                                .border_1()
                                .border_color(if is_sel {
                                    theme.primary
                                } else {
                                    theme.border
                                })
                                .bg(if is_sel {
                                    theme.primary.opacity(0.12)
                                } else {
                                    theme.background.opacity(0.8)
                                })
                                .text_size(SMALL)
                                .text_color(if is_sel {
                                    theme.primary
                                } else {
                                    theme.foreground
                                })
                                .when(interactive, |el| {
                                    el.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                                        {
                                            let mut store = this.ui_cards_state.borrow_mut();
                                            let st = store.forms.entry(key).or_default();
                                            st.selects.insert(fname.clone(), val.clone());
                                        }
                                        this.bump_ui_card_rev(cx);
                                    }))
                                })
                                .child(opt.clone()),
                        );
                    }
                    field_box = field_box.child(pills);
                }
                _ => {
                    field_box = field_box.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.))
                            .text_size(SMALL)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(label)
                            .when(field.required, |row| {
                                row.child(div().text_color(theme.danger).child("*"))
                            }),
                    );
                    if let Some(input) = inputs_snap.get(&field.name) {
                        let el = if matches!(field.kind, FormFieldKind::Password) {
                            Input::new(input)
                                .mask_toggle()
                                .disabled(!interactive)
                                .text_size(TEXT)
                        } else {
                            Input::new(input).disabled(!interactive).text_size(TEXT)
                        };
                        field_box = field_box.child(el);
                    }
                }
            }

            if !field.hint.trim().is_empty() {
                field_box = field_box.child(
                    div()
                        .text_size(TINY)
                        .text_color(theme.muted_foreground)
                        .child(field.hint.clone()),
                );
            }
            fields_col = fields_col.child(field_box);
        }
        container = container.child(fields_col);

        if let Some(err) = error {
            container = container.child(
                div()
                    .text_size(SMALL)
                    .text_color(theme.danger)
                    .child(err),
            );
        }

        if interactive {
            let form_submit = form.clone();
            let submit_text = if form.submit_label.trim().is_empty() {
                t("Submit").to_string()
            } else {
                form.submit_label.clone()
            };
            container = container.child(
                div()
                    .pt(layout::SPACE_2)
                    .border_t_1()
                    .border_color(theme.border.opacity(0.6))
                    .flex()
                    .justify_end()
                    .child(
                        Button::new(("form-submit", key.1 * 64 + key.2))
                            .small()
                            .primary()
                            .disabled(!all_required_filled)
                            .app_label(submit_text)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.submit_form_card(key, &form_submit, cx);
                            })),
                    ),
            );
        } else if submitted.is_some() {
            container = container.child(
                div()
                    .flex()
                    .items_center()
                    .gap(layout::SPACE_1)
                    .text_size(SMALL)
                    .text_color(theme.muted_foreground)
                    .child(
                        Icon::new(IconName::CircleCheck)
                            .size(px(13.))
                            .text_color(theme.primary),
                    )
                    .child(t("Submitted")),
            );
        }

        container.into_any_element()
    }

    // -------------------------------------------------------------------------
    // Sortable Data Table Card
    // -------------------------------------------------------------------------

    fn toggle_table_sort(&mut self, key: UiCardKey, col_ix: usize, cx: &mut Context<Self>) {
        {
            let mut store = self.ui_cards_state.borrow_mut();
            let st = store.tables.entry(key).or_default();
            st.sort = match st.sort {
                Some((c, true)) if c == col_ix => Some((col_ix, false)),
                Some((c, false)) if c == col_ix => None,
                _ => Some((col_ix, true)),
            };
        }
        self.bump_ui_card_rev(cx);
    }

    fn copy_table(&mut self, key: UiCardKey, kind: &'static str, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        {
            let mut store = self.ui_cards_state.borrow_mut();
            store.tables.entry(key).or_default().copied = Some(kind);
        }
        self.bump_ui_card_rev(cx);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1400))
                .await;
            this.update(cx, |this, cx| {
                let mut changed = false;
                if let Some(st) = this.ui_cards_state.borrow_mut().tables.get_mut(&key)
                    && st.copied == Some(kind)
                {
                    st.copied = None;
                    changed = true;
                }
                if changed {
                    this.bump_ui_card_rev(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn render_table_card(
        &self,
        key: UiCardKey,
        table: &TableCardData,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let (sort, copied) = {
            let store = self.ui_cards_state.borrow();
            store
                .tables
                .get(&key)
                .map(|s| (s.sort, s.copied))
                .unwrap_or((None, None))
        };

        let mut row_indices: Vec<usize> = (0..table.rows.len()).collect();
        if let Some((col_ix, asc)) = sort {
            row_indices.sort_by(|&a, &b| {
                let va = table.rows[a].get(col_ix).map(String::as_str).unwrap_or("");
                let vb = table.rows[b].get(col_ix).map(String::as_str).unwrap_or("");
                let ord = match (va.trim().parse::<f64>(), vb.trim().parse::<f64>()) {
                    (Ok(na), Ok(nb)) => na.total_cmp(&nb),
                    _ => va.to_lowercase().cmp(&vb.to_lowercase()),
                };
                if asc { ord } else { ord.reverse() }
            });
        }

        let card_id = key.1 * 64 + key.2;
        let csv_table = table.clone();
        let md_table = table.clone();

        let mut container = div()
            .w_full()
            .min_w_0()
            .mt(layout::SPACE_2)
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .overflow_hidden()
            .flex()
            .flex_col();

        // Toolbar header
        container = container.child(
            div()
                .w_full()
                .px(layout::SPACE_3)
                .py(px(8.))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.35))
                .flex()
                .items_center()
                .justify_between()
                .gap(layout::SPACE_2)
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(TEXT)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(if table.title.trim().is_empty() {
                                    format!("{} rows", table.rows.len())
                                } else {
                                    table.title.clone()
                                }),
                        )
                        .when(!table.description.trim().is_empty(), |col| {
                            col.child(
                                div()
                                    .text_size(TINY)
                                    .text_color(theme.muted_foreground)
                                    .child(table.description.clone()),
                            )
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(layout::SPACE_1)
                        .child(
                            Button::new(("table-csv", card_id))
                                .small()
                                .ghost()
                                .app_icon(if copied == Some("csv") {
                                    IconName::Check
                                } else {
                                    IconName::Copy
                                })
                                .app_label(if copied == Some("csv") {
                                    t("Copied")
                                } else {
                                    t("Copy CSV")
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy_table(key, "csv", table_to_csv(&csv_table), cx);
                                })),
                        )
                        .child(
                            Button::new(("table-md", card_id))
                                .small()
                                .ghost()
                                .app_icon(if copied == Some("md") {
                                    IconName::Check
                                } else {
                                    IconName::Copy
                                })
                                .app_label(if copied == Some("md") {
                                    t("Copied")
                                } else {
                                    t("Copy Markdown")
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy_table(key, "md", table_to_markdown(&md_table), cx);
                                })),
                        ),
                ),
        );

        // Column header row
        let mut header_row = div()
            .w_full()
            .flex()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.22));
        for (col_ix, col_name) in table.columns.iter().enumerate() {
            let sort_mark = match sort {
                Some((c, true)) if c == col_ix => Some("↑"),
                Some((c, false)) if c == col_ix => Some("↓"),
                _ => None,
            };
            header_row = header_row.child(
                div()
                    .id(("table-col", card_id * 32 + col_ix))
                    .flex_1()
                    .min_w_0()
                    .px(layout::SPACE_3)
                    .py(px(7.))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .text_size(SMALL)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .cursor_pointer()
                    .hover(|h| h.bg(theme.secondary.opacity(0.45)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_table_sort(key, col_ix, cx);
                    }))
                    .child(div().min_w_0().overflow_hidden().text_ellipsis().child(col_name.clone()))
                    .when_some(sort_mark, |row, mark| {
                        row.child(div().flex_none().text_color(theme.primary).child(mark))
                    }),
            );
        }
        container = container.child(header_row);

        // Body rows
        let row_count = row_indices.len();
        for (pos, row_ix) in row_indices.into_iter().enumerate() {
            let row = &table.rows[row_ix];
            let mut tr = div()
                .w_full()
                .flex()
                .when(pos + 1 < row_count, |el| {
                    el.border_b_1().border_color(theme.border.opacity(0.5))
                })
                .when(pos % 2 == 1, |el| el.bg(theme.secondary.opacity(0.10)));
            for col_ix in 0..table.columns.len() {
                let cell = row.get(col_ix).cloned().unwrap_or_default();
                tr = tr.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .px(layout::SPACE_3)
                        .py(px(7.))
                        .text_size(SMALL)
                        .line_height(relative(1.45))
                        .text_color(theme.foreground)
                        .child(cell),
                );
            }
            container = container.child(tr);
        }

        container.into_any_element()
    }

    // -------------------------------------------------------------------------
    // Layer 2: Chart, Map, and Interactive WebView Widget Cards
    // -------------------------------------------------------------------------

    fn render_chart_card(
        &self,
        key: UiCardKey,
        chart: &ChartCardData,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let dark = theme.is_dark();
        let png = render_svg_to_cached_png(&render_chart_svg(chart, dark), 2.0);
        let card_id = key.1 * 64 + key.2;
        let thread_id = key.0;
        let heading = if chart.title.trim().is_empty() {
            t("Chart").to_string()
        } else {
            chart.title.clone()
        };
        let open_title = heading.clone();
        let open_card = UiCard::Chart(chart.clone());

        let mut container = div()
            .w_full()
            .min_w_0()
            .mt(layout::SPACE_2)
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .overflow_hidden()
            .flex()
            .flex_col();

        // Header
        container = container.child(
            div()
                .w_full()
                .px(layout::SPACE_3)
                .py(px(8.))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.35))
                .flex()
                .items_center()
                .justify_between()
                .gap(layout::SPACE_2)
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(TEXT)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(heading),
                        )
                        .when(!chart.subtitle.trim().is_empty(), |col| {
                            col.child(
                                div()
                                    .text_size(TINY)
                                    .text_color(theme.muted_foreground)
                                    .child(chart.subtitle.clone()),
                            )
                        }),
                )
                .child(
                    Button::new(("chart-open", card_id))
                        .small()
                        .outline()
                        .app_icon(IconName::ExternalLink)
                        .app_label(t("Interactive View"))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(AgentPanelEvent::OpenGenerativeUi {
                                thread_id,
                                title: open_title.clone(),
                                card: open_card.clone(),
                            });
                        })),
                ),
        );

        // Inline HiDPI vector chart preview
        if let Some(path) = png {
            container = container.child(
                div()
                    .w_full()
                    .px(layout::SPACE_2)
                    .pt(layout::SPACE_2)
                    .child(
                        img(path)
                            .w_full()
                            .h(px(210.))
                            .rounded_lg()
                            .object_fit(ObjectFit::Contain),
                    ),
            );
        }

        // Crisp native GPUI axis labels row for cartesian charts (or slice summary for pie)
        if !chart.labels.is_empty() {
            let max_labels = 8usize;
            let step = ((chart.labels.len() as f64) / (max_labels as f64))
                .ceil()
                .max(1.0) as usize;
            let shown: Vec<String> = chart
                .labels
                .iter()
                .enumerate()
                .filter(|(i, _)| i % step == 0 || i + 1 == chart.labels.len())
                .map(|(_, l)| l.clone())
                .collect();
            let mut axis_row = div()
                .w_full()
                .px(layout::SPACE_4)
                .pb(layout::SPACE_2)
                .flex()
                .items_center()
                .justify_between()
                .gap(layout::SPACE_1);
            for label in shown {
                axis_row = axis_row.child(
                    div()
                        .text_size(TINY)
                        .text_color(theme.muted_foreground)
                        .child(label),
                );
            }
            container = container.child(axis_row);
        }

        // Series legend chips (with min/max summary)
        if !chart.series.is_empty() {
            const PALETTE: &[u32] = &[
                0x3b82f6, 0x10b981, 0xf59e0b, 0xef4444, 0x8b5cf6, 0x06b6d4, 0xec4899, 0x84cc16,
            ];
            let mut legend = div()
                .px(layout::SPACE_3)
                .pb(layout::SPACE_2)
                .flex()
                .flex_wrap()
                .items_center()
                .gap(layout::SPACE_3);
            for (idx, s) in chart.series.iter().enumerate() {
                let swatch = rgb(PALETTE[idx % PALETTE.len()]);
                let last_val = s
                    .values
                    .last()
                    .filter(|v| v.is_finite())
                    .map(|v| format!("{v:.1}{}", chart.unit))
                    .unwrap_or_default();
                legend = legend.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(TINY)
                        .text_color(theme.muted_foreground)
                        .child(div().size(px(8.)).rounded_full().bg(swatch))
                        .child(if last_val.is_empty() {
                            s.name.clone()
                        } else {
                            format!("{} ({last_val})", s.name)
                        }),
                );
            }
            container = container.child(legend);
        }

        container.into_any_element()
    }

    fn render_map_card(
        &self,
        key: UiCardKey,
        map: &MapCardData,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let dark = theme.is_dark();
        let png = render_svg_to_cached_png(&render_map_svg(map, dark), 2.0);
        let card_id = key.1 * 64 + key.2;
        let thread_id = key.0;
        let heading = if map.title.trim().is_empty() {
            t("Map").to_string()
        } else {
            map.title.clone()
        };
        let open_title = heading.clone();
        let open_card = UiCard::Map(map.clone());

        let mut container = div()
            .w_full()
            .min_w_0()
            .mt(layout::SPACE_2)
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .overflow_hidden()
            .flex()
            .flex_col();

        // Header
        container = container.child(
            div()
                .w_full()
                .px(layout::SPACE_3)
                .py(px(8.))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.35))
                .flex()
                .items_center()
                .justify_between()
                .gap(layout::SPACE_2)
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(layout::SPACE_2)
                                .child(
                                    Icon::new(IconName::Globe)
                                        .size(ICON)
                                        .text_color(theme.primary),
                                )
                                .child(
                                    div()
                                        .text_size(TEXT)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(heading),
                                ),
                        )
                        .when(!map.subtitle.trim().is_empty(), |col| {
                            col.child(
                                div()
                                    .text_size(TINY)
                                    .text_color(theme.muted_foreground)
                                    .child(map.subtitle.clone()),
                            )
                        }),
                )
                .child(
                    Button::new(("map-open", card_id))
                        .small()
                        .primary()
                        .app_icon(IconName::ExternalLink)
                        .app_label(t("Interactive Map"))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(AgentPanelEvent::OpenGenerativeUi {
                                thread_id,
                                title: open_title.clone(),
                                card: open_card.clone(),
                            });
                        })),
                ),
        );

        // Inline HiDPI mini-map preview
        if let Some(path) = png {
            container = container.child(
                div()
                    .w_full()
                    .p(layout::SPACE_2)
                    .child(
                        img(path)
                            .w_full()
                            .h(px(210.))
                            .rounded_lg()
                            .object_fit(ObjectFit::Cover),
                    ),
            );
        }

        // Compact marker rows (up to 6 inline; all visible in Interactive Map)
        if !map.markers.is_empty() {
            let mut markers_col = div()
                .px(layout::SPACE_3)
                .pb(layout::SPACE_2)
                .flex()
                .flex_col()
                .gap(px(4.));
            for (idx, m) in map.markers.iter().take(6).enumerate() {
                let osm_url = format!(
                    "https://www.openstreetmap.org/?mlat={:.5}&mlon={:.5}#map=15/{:.5}/{:.5}",
                    m.lat, m.lng, m.lat, m.lng
                );
                let title = if m.label.trim().is_empty() {
                    format!("Location {}", idx + 1)
                } else {
                    m.label.clone()
                };
                markers_col = markers_col.child(
                    div()
                        .id(("map-marker", card_id * 16 + idx))
                        .px(layout::SPACE_2)
                        .py(px(5.))
                        .rounded_md()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(layout::SPACE_2)
                        .cursor_pointer()
                        .hover(|h| h.bg(theme.secondary.opacity(0.45)))
                        .on_click(move |_, _, cx| cx.open_url(&osm_url))
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(layout::SPACE_2)
                                .child(
                                    div()
                                        .flex_none()
                                        .size(px(18.))
                                        .rounded_full()
                                        .bg(theme.primary.opacity(0.16))
                                        .text_size(TINY)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.primary)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(format!("{}", idx + 1)),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .text_size(SMALL)
                                        .text_color(theme.foreground)
                                        .child(title),
                                )
                                .when(!m.description.trim().is_empty(), |row| {
                                    row.child(
                                        div()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .whitespace_nowrap()
                                            .text_size(TINY)
                                            .text_color(theme.muted_foreground)
                                            .child(format!("· {}", m.description)),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(TINY)
                                .text_color(theme.muted_foreground)
                                .child(format!("{:.4}, {:.4}", m.lat, m.lng)),
                        ),
                );
            }
            container = container.child(markers_col);
        }

        container.into_any_element()
    }

    fn render_widget_card(
        &self,
        key: UiCardKey,
        widget: &WidgetCardData,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let card_id = key.1 * 64 + key.2;
        let thread_id = key.0;
        let heading = if widget.title.trim().is_empty() {
            t("Interactive GUI").to_string()
        } else {
            widget.title.clone()
        };
        let open_title = heading.clone();
        let open_card = UiCard::Widget(widget.clone());
        let html_copy = widget.html.clone();
        let is_copied = self
            .ui_cards_state
            .borrow()
            .copied_widgets
            .get(&key)
            .copied()
            .unwrap_or(false);

        div()
            .w_full()
            .min_w_0()
            .mt(layout::SPACE_2)
            .p(layout::SPACE_3)
            .rounded_xl()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.32))
            .flex()
            .flex_col()
            .gap(layout::SPACE_2)
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(layout::SPACE_2)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(layout::SPACE_2)
                                    .child(
                                        Icon::new(IconName::LayoutGrid)
                                            .size(ICON)
                                            .text_color(theme.primary),
                                    )
                                    .child(
                                        div()
                                            .text_size(TEXT)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .child(heading),
                                    )
                                    .child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded_md()
                                            .bg(theme.primary.opacity(0.12))
                                            .text_size(TINY)
                                            .text_color(theme.primary)
                                            .child(t("Interactive GUI")),
                                    ),
                            )
                            .when(!widget.subtitle.trim().is_empty(), |col| {
                                col.child(
                                    div()
                                        .text_size(SMALL)
                                        .text_color(theme.muted_foreground)
                                        .child(widget.subtitle.clone()),
                                )
                            })
                            .when(!widget.description.trim().is_empty(), |col| {
                                col.child(
                                    div()
                                        .text_size(SMALL)
                                        .line_height(relative(1.5))
                                        .text_color(theme.muted_foreground)
                                        .child(widget.description.clone()),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .pt(layout::SPACE_1)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(layout::SPACE_2)
                    .child(
                        Button::new(("widget-open", card_id))
                            .small()
                            .primary()
                            .app_icon(IconName::ExternalLink)
                            .app_label(t("Open Interactive UI"))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(AgentPanelEvent::OpenGenerativeUi {
                                    thread_id,
                                    title: open_title.clone(),
                                    card: open_card.clone(),
                                });
                            })),
                    )
                    .child(
                        Button::new(("widget-copy", card_id))
                            .small()
                            .ghost()
                            .app_icon(if is_copied { IconName::Check } else { IconName::Copy })
                            .app_label(if is_copied { t("Copied") } else { t("Copy HTML") })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(html_copy.clone()));
                                this.ui_cards_state.borrow_mut().copied_widgets.insert(key, true);
                                this.bump_ui_card_rev(cx);
                                cx.spawn(async move |this, cx| {
                                    cx.background_executor()
                                        .timer(std::time::Duration::from_millis(1400))
                                        .await;
                                    this.update(cx, |this, cx| {
                                        this.ui_cards_state
                                            .borrow_mut()
                                            .copied_widgets
                                            .remove(&key);
                                        this.bump_ui_card_rev(cx);
                                    })
                                    .ok();
                                })
                                .detach();
                            })),
                    ),
            )
            .into_any_element()
    }
}

fn author_initials(name: &str, handle: &str) -> String {
    let source = if !name.trim().is_empty() {
        name.trim()
    } else {
        handle.trim().trim_start_matches('@')
    };
    let mut out = String::new();
    for word in source.split_whitespace().take(2) {
        if let Some(ch) = word.chars().next() {
            out.push(ch.to_ascii_uppercase());
        }
    }
    if out.is_empty() {
        "•".to_string()
    } else {
        out
    }
}
