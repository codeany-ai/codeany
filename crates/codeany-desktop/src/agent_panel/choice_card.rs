//! Interactive multiple-choice question card rendered inline inside a turn.
//!
//! Single-question single-select prompts submit immediately on click for a
//! zero-friction flow; multi-question or multi-select prompts let the user
//! pick each answer (or type a custom "Other…" reply) and submit once.

use std::collections::HashMap;

use codeany_core::turn_cards::{
    ChoiceAnswer, ChoiceCardData, ChoiceQuestion, choice_answers_from_question_map,
    choice_card_from_questions, format_choice_answer, match_answered_choices,
    question_answers_to_map,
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

use super::AgentPanel;

const SMALL: Rems = rems(0.85);

/// Per-card draft selection state while the user is answering an interactive
/// choice card, keyed by `(thread_id, item_ix)`.
#[derive(Default)]
pub(super) struct ChoiceCardDraft {
    /// Selected option indices per question (`q_ix -> Vec<opt_ix>`).
    pub selected: HashMap<usize, Vec<usize>>,
    /// Whether the "Other…" custom input row is open for a question.
    pub custom_open: HashMap<usize, bool>,
    /// Lazily created inline text inputs per question.
    pub custom_inputs: HashMap<usize, Entity<InputState>>,
    /// Subscriptions for those inline inputs.
    pub _subscriptions: Vec<Subscription>,
    /// Snapshot of answers once the user clicks Submit (before the next turn
    /// arrives or while the card stays visible in the same turn).
    pub submitted: Option<Vec<ChoiceAnswer>>,
}

impl ChoiceCardDraft {
    fn answers_for(&self, card: &ChoiceCardData, cx: &App) -> Vec<ChoiceAnswer> {
        (0..card.questions.len())
            .map(|q_ix| {
                let selected = self.selected.get(&q_ix).cloned().unwrap_or_default();
                let custom = if self.custom_open.get(&q_ix).copied().unwrap_or(false) {
                    self.custom_inputs
                        .get(&q_ix)
                        .map(|input| input.read(cx).value().to_string())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                ChoiceAnswer { selected, custom }
            })
            .collect()
    }
}

impl AgentPanel {
    fn bump_choice_card_rev(&mut self, cx: &mut Context<Self>) {
        self.choice_card_rev = self.choice_card_rev.wrapping_add(1);
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn toggle_choice_option(
        &mut self,
        thread_id: u64,
        item_ix: usize,
        card: &ChoiceCardData,
        native_request_id: Option<&str>,
        q_ix: usize,
        opt_ix: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(question) = card.questions.get(q_ix) else {
            return;
        };
        let key = (thread_id, item_ix);
        let instant_submit = card.questions.len() == 1 && !question.multi_select;

        {
            let draft = self.choice_card_drafts.entry(key).or_default();
            if draft.submitted.is_some() {
                return;
            }
            if question.multi_select {
                let entry = draft.selected.entry(q_ix).or_default();
                if let Some(pos) = entry.iter().position(|&ix| ix == opt_ix) {
                    entry.remove(pos);
                } else {
                    entry.push(opt_ix);
                    entry.sort_unstable();
                }
            } else {
                draft.selected.insert(q_ix, vec![opt_ix]);
                // Choosing a preset option closes the "Other…" free-text row on single-select.
                draft.custom_open.insert(q_ix, false);
            }
        }

        if instant_submit {
            self.submit_choice_card(thread_id, item_ix, card, native_request_id, cx);
        } else {
            self.bump_choice_card_rev(cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn toggle_choice_custom(
        &mut self,
        thread_id: u64,
        item_ix: usize,
        card: ChoiceCardData,
        native_request_id: Option<String>,
        q_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(question) = card.questions.get(q_ix) else {
            return;
        };
        let multi_select = question.multi_select;
        let key = (thread_id, item_ix);

        let now_open = {
            let draft = self.choice_card_drafts.entry(key).or_default();
            if draft.submitted.is_some() {
                return;
            }
            let open = !draft.custom_open.get(&q_ix).copied().unwrap_or(false);
            draft.custom_open.insert(q_ix, open);
            if open && !multi_select {
                draft.selected.remove(&q_ix);
            }
            open
        };

        if now_open {
            let input = {
                let draft = self.choice_card_drafts.entry(key).or_default();
                if let Some(existing) = draft.custom_inputs.get(&q_ix) {
                    existing.clone()
                } else {
                    let input = cx.new(|cx| {
                        InputState::new(window, cx).placeholder(t("Type your answer…"))
                    });
                    let card_for_enter = card.clone();
                    let req_for_enter = native_request_id.clone();
                    let mut had_text = false;
                    let sub = cx.subscribe(&input, move |this: &mut Self, input, event: &InputEvent, cx| {
                        match event {
                            InputEvent::Change => {
                                let has_text = !input.read(cx).value().trim().is_empty();
                                if has_text != had_text {
                                    had_text = has_text;
                                    this.bump_choice_card_rev(cx);
                                }
                            }
                            InputEvent::PressEnter { .. } => {
                                this.submit_choice_card(
                                    thread_id,
                                    item_ix,
                                    &card_for_enter,
                                    req_for_enter.as_deref(),
                                    cx,
                                );
                            }
                            _ => {}
                        }
                    });
                    draft.custom_inputs.insert(q_ix, input.clone());
                    draft._subscriptions.push(sub);
                    input
                }
            };
            input.update(cx, |state, cx| state.focus(window, cx));
        }

        self.bump_choice_card_rev(cx);
    }

    fn apply_recommended_choices(
        &mut self,
        thread_id: u64,
        item_ix: usize,
        card: &ChoiceCardData,
        cx: &mut Context<Self>,
    ) {
        let key = (thread_id, item_ix);
        let draft = self.choice_card_drafts.entry(key).or_default();
        if draft.submitted.is_some() {
            return;
        }
        for (q_ix, q) in card.questions.iter().enumerate() {
            let rec_indices: Vec<usize> = q
                .options
                .iter()
                .enumerate()
                .filter_map(|(ix, opt)| opt.recommended.then_some(ix))
                .collect();
            if !rec_indices.is_empty() {
                if q.multi_select {
                    draft.selected.insert(q_ix, rec_indices);
                } else {
                    draft.selected.insert(q_ix, vec![rec_indices[0]]);
                    draft.custom_open.insert(q_ix, false);
                }
            }
        }
        self.bump_choice_card_rev(cx);
    }

    fn submit_choice_card(
        &mut self,
        thread_id: u64,
        item_ix: usize,
        card: &ChoiceCardData,
        native_request_id: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let key = (thread_id, item_ix);
        let answers = match self.choice_card_drafts.get(&key) {
            Some(draft) if draft.submitted.is_none() => draft.answers_for(card, cx),
            _ => return,
        };
        if let Some(request_id) = native_request_id {
            let Some(map) = question_answers_to_map(card, &answers) else {
                return;
            };
            if let Some(draft) = self.choice_card_drafts.get_mut(&key) {
                draft.submitted = Some(answers);
            }
            self.choice_card_rev = self.choice_card_rev.wrapping_add(1);
            let req_id = request_id.to_string();
            self.hub.update(cx, |hub, cx| hub.answer_question(thread_id, req_id, Some(map), cx));
            cx.notify();
            return;
        }
        let Some(reply) = format_choice_answer(card, &answers) else {
            return;
        };
        if let Some(draft) = self.choice_card_drafts.get_mut(&key) {
            draft.submitted = Some(answers);
        }
        self.choice_card_rev = self.choice_card_rev.wrapping_add(1);
        self.resume_thread_after_card(thread_id, reply, cx);
    }

    /// Render a native protocol question card (`ChatItem::Question`, e.g. Claude
    /// `AskUserQuestion` or Codex `item/tool/requestUserInput`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_native_question_card(
        &self,
        thread_id: u64,
        item_ix: usize,
        request_id: &str,
        questions: &[agl::protocol::QuestionItem],
        resolved_answers: Option<&HashMap<String, Vec<String>>>,
        resolved_by: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let card = choice_card_from_questions(questions);
        let answered = resolved_answers.map(|m| choice_answers_from_question_map(&card, m));
        let can_interact = resolved_by.is_none();
        self.render_choice_card_inner(
            thread_id,
            item_ix,
            &card,
            Some(request_id),
            can_interact,
            answered,
            resolved_by,
            cx,
        )
    }

    /// Render an inline interactive multiple-choice card for an assistant turn.
    pub(super) fn render_choice_card(
        &self,
        thread_id: u64,
        item_ix: usize,
        card: &ChoiceCardData,
        can_interact: bool,
        next_user_text: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let answered = next_user_text.and_then(|text| match_answered_choices(card, text));
        self.render_choice_card_inner(thread_id, item_ix, card, None, can_interact, answered, None, cx)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_choice_card_inner(
        &self,
        thread_id: u64,
        item_ix: usize,
        card: &ChoiceCardData,
        native_request_id: Option<&str>,
        can_interact: bool,
        resolved_answers: Option<Vec<ChoiceAnswer>>,
        resolved_by: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let key = (thread_id, item_ix);
        let draft = self.choice_card_drafts.get(&key);

        // Resolve answered state from either the local draft submission or the
        // persisted resolution / following user turn.
        let answered = draft
            .and_then(|d| d.submitted.clone())
            .or(resolved_answers);
        let interactive = can_interact && answered.is_none();

        let current_answers: Vec<ChoiceAnswer> = if let Some(ref ans) = answered {
            ans.clone()
        } else if let Some(d) = draft {
            d.answers_for(card, cx)
        } else {
            vec![ChoiceAnswer::default(); card.questions.len()]
        };

        let total_questions = card.questions.len();
        let answered_count = current_answers.iter().filter(|a| a.is_answered()).count();
        let all_answered = total_questions > 0 && answered_count == total_questions;
        let single_instant = total_questions == 1 && !card.questions[0].multi_select;
        let single_custom_open = single_instant
            && draft.is_some_and(|d| d.custom_open.get(&0).copied().unwrap_or(false));
        let has_any_recommended = card
            .questions
            .iter()
            .any(|q| q.options.iter().any(|o| o.recommended));

        let mut body = div()
            .w_full()
            .min_w_0()
            .mt(layout::SPACE_2)
            .p(layout::SPACE_3)
            .rounded_xl()
            .border_1()
            .border_color(if interactive {
                theme.border
            } else {
                theme.border.opacity(0.65)
            })
            .bg(theme.secondary.opacity(if interactive { 0.32 } else { 0.20 }))
            .flex()
            .flex_col()
            .gap(layout::SPACE_4);

        for (q_ix, question) in card.questions.iter().enumerate() {
            let q_answer = current_answers.get(q_ix);
            let custom_open = interactive
                && draft.is_some_and(|d| d.custom_open.get(&q_ix).copied().unwrap_or(false));
            let custom_input = draft.and_then(|d| d.custom_inputs.get(&q_ix).cloned());

            body = body.child(self.render_choice_question(
                thread_id,
                item_ix,
                card,
                native_request_id,
                q_ix,
                total_questions,
                question,
                q_answer,
                interactive,
                custom_open,
                custom_input,
                &theme,
                cx,
            ));
        }

        // Footer bar: actions when interactive, or subtle answered status when historical.
        if interactive {
            let show_submit_bar = !single_instant || single_custom_open;
            if show_submit_bar {
                let card_rec = card.clone();
                let card_submit = card.clone();
                let req_submit = native_request_id.map(str::to_string);
                body = body.child(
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
                                .text_size(SMALL)
                                .text_color(theme.muted_foreground)
                                .child(if total_questions > 1 {
                                    tf(
                                        "{done}/{total} selected",
                                        &[
                                            ("done", answered_count.to_string()),
                                            ("total", total_questions.to_string()),
                                        ],
                                    )
                                } else {
                                    String::new()
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(layout::SPACE_2)
                                .when(has_any_recommended && !single_custom_open, |row| {
                                    row.child(
                                        Button::new(("choice-use-rec", item_ix))
                                            .small()
                                            .ghost()
                                            .app_label(t("Use recommended"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.apply_recommended_choices(
                                                    thread_id,
                                                    item_ix,
                                                    &card_rec,
                                                    cx,
                                                );
                                            })),
                                    )
                                })
                                .child(
                                    Button::new(("choice-submit", item_ix))
                                        .small()
                                        .primary()
                                        .disabled(!all_answered)
                                        .app_label(t("Submit"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.submit_choice_card(
                                                thread_id,
                                                item_ix,
                                                &card_submit,
                                                req_submit.as_deref(),
                                                cx,
                                            );
                                        })),
                                ),
                        ),
                );
            } else {
                body = body.child(
                    div()
                        .text_size(SMALL)
                        .text_color(theme.muted_foreground)
                        .child(t("Click an option to reply")),
                );
            }
        } else if answered.is_some() || resolved_by.is_some() {
            let status_label = match resolved_by {
                Some("timeout") => t("Timed out"),
                Some("cancelled") => t("Cancelled"),
                _ => t("Answered"),
            };
            body = body.child(
                div()
                    .pt(layout::SPACE_1)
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
                    .child(status_label),
            );
        }

        body.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_choice_question(
        &self,
        thread_id: u64,
        item_ix: usize,
        card: &ChoiceCardData,
        native_request_id: Option<&str>,
        q_ix: usize,
        total_questions: usize,
        question: &ChoiceQuestion,
        answer: Option<&ChoiceAnswer>,
        interactive: bool,
        custom_open: bool,
        custom_input: Option<Entity<InputState>>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut section = div().w_full().min_w_0().flex().flex_col().gap(layout::SPACE_2);

        if !question.prompt.is_empty() || question.header.is_some() || total_questions > 1 {
            let mut header = div()
                .w_full()
                .min_w_0()
                .flex()
                .items_start()
                .gap(layout::SPACE_2);
            if total_questions > 1 {
                header = header.child(
                    div()
                        .flex_none()
                        .mt(px(2.))
                        .px(px(6.))
                        .py(px(1.))
                        .rounded_md()
                        .bg(theme.secondary)
                        .text_size(SMALL)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child(format!("{}/{}", q_ix + 1, total_questions)),
                );
            }
            if let Some(ref chip) = question.header
                && !chip.is_empty()
            {
                header = header.child(
                    div()
                        .flex_none()
                        .mt(px(2.))
                        .px(px(6.))
                        .py(px(1.))
                        .rounded_md()
                        .bg(theme.primary.opacity(0.10))
                        .text_size(SMALL)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.primary)
                        .child(chip.clone()),
                );
            }
            if !question.prompt.is_empty() {
                header = header.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(TEXT)
                        .font_weight(FontWeight::MEDIUM)
                        .line_height(relative(1.5))
                        .text_color(theme.foreground)
                        .child(crate::style::markdown(
                            ("choice-prompt", item_ix * 64 + q_ix),
                            question.prompt.clone(),
                            cx,
                        )),
                );
            }
            if question.multi_select {
                header = header.child(
                    div()
                        .flex_none()
                        .mt(px(2.))
                        .px(px(6.))
                        .py(px(1.))
                        .rounded_md()
                        .bg(theme.secondary)
                        .text_size(SMALL)
                        .text_color(theme.muted_foreground)
                        .child(t("Multi-select")),
                );
            }
            section = section.child(header);
        }

        let mut options_col = div().w_full().min_w_0().flex().flex_col().gap(px(6.));
        for (opt_ix, opt) in question.options.iter().enumerate() {
            let is_selected = answer.is_some_and(|a| a.selected.contains(&opt_ix));
            let row_id = item_ix * 1024 + q_ix * 32 + opt_ix;
            let card_click = card.clone();
            let req_click = native_request_id.map(str::to_string);

            let indicator = if question.multi_select {
                div()
                    .flex_none()
                    .mt(px(3.))
                    .size(px(16.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(if is_selected {
                        theme.primary
                    } else {
                        theme.muted_foreground.opacity(0.45)
                    })
                    .when(is_selected, |el| {
                        el.bg(theme.primary).flex().items_center().justify_center().child(
                            Icon::new(IconName::Check)
                                .size(px(11.))
                                .text_color(theme.primary_foreground),
                        )
                    })
            } else {
                div()
                    .flex_none()
                    .mt(px(3.))
                    .size(px(16.))
                    .rounded_full()
                    .border_1()
                    .border_color(if is_selected {
                        theme.primary
                    } else {
                        theme.muted_foreground.opacity(0.45)
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(is_selected, |el| {
                        el.bg(theme.primary).child(
                            div()
                                .size(px(6.))
                                .rounded_full()
                                .bg(theme.primary_foreground),
                        )
                    })
            };

            let opt_row = div()
                .id(("choice-opt", row_id))
                .w_full()
                .min_w_0()
                .px(layout::SPACE_3)
                .py(px(8.))
                .rounded_lg()
                .border_1()
                .border_color(if is_selected {
                    theme.primary.opacity(0.8)
                } else {
                    theme.border.opacity(0.85)
                })
                .bg(if is_selected {
                    theme.primary.opacity(0.10)
                } else {
                    theme.background.opacity(0.75)
                })
                .flex()
                .items_start()
                .gap(layout::SPACE_2)
                .when(interactive, |el| {
                    el.cursor_pointer()
                        .hover(|h| {
                            h.border_color(theme.primary.opacity(0.55)).bg(if is_selected {
                                theme.primary.opacity(0.14)
                            } else {
                                theme.secondary.opacity(0.65)
                            })
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_choice_option(
                                thread_id,
                                item_ix,
                                &card_click,
                                req_click.as_deref(),
                                q_ix,
                                opt_ix,
                                cx,
                            );
                        }))
                })
                .child(indicator)
                .child(
                    div()
                        .flex_none()
                        .mt(px(1.))
                        .min_w(px(18.))
                        .text_size(SMALL)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if is_selected {
                            theme.primary
                        } else {
                            theme.muted_foreground
                        })
                        .child(opt.key.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_size(TEXT)
                                .line_height(relative(1.5))
                                .text_color(theme.foreground)
                                .child(crate::style::markdown(
                                    ("choice-opt-md", row_id),
                                    opt.text.clone(),
                                    cx,
                                )),
                        )
                        .when_some(opt.description.clone(), |col, desc| {
                            col.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .text_size(SMALL)
                                    .line_height(relative(1.45))
                                    .text_color(theme.muted_foreground)
                                    .child(crate::style::markdown(
                                        ("choice-opt-desc", row_id),
                                        desc,
                                        cx,
                                    )),
                            )
                        })
                        .when(opt.recommended, |col| {
                            col.child(
                                div().flex().child(
                                    div()
                                        .px(px(6.))
                                        .py(px(1.))
                                        .rounded_md()
                                        .bg(theme.primary.opacity(0.12))
                                        .text_size(SMALL)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.primary)
                                        .child(t("Recommended")),
                                ),
                            )
                        }),
                );

            options_col = options_col.child(opt_row);
        }

        // Optional "Other…" row when interactive (or if a custom answer was submitted).
        if interactive {
            let custom_id = item_ix * 1024 + q_ix * 32 + 30;
            let card_custom = card.clone();
            let req_custom = native_request_id.map(str::to_string);
            let other_row = div()
                .id(("choice-other", custom_id))
                .w_full()
                .min_w_0()
                .px(layout::SPACE_3)
                .py(px(8.))
                .rounded_lg()
                .border_1()
                .border_color(if custom_open {
                    theme.primary.opacity(0.8)
                } else {
                    theme.border.opacity(0.65)
                })
                .bg(if custom_open {
                    theme.primary.opacity(0.08)
                } else {
                    theme.background.opacity(0.45)
                })
                .flex()
                .items_center()
                .gap(layout::SPACE_2)
                .cursor_pointer()
                .hover(|h| {
                    h.border_color(theme.primary.opacity(0.5))
                        .bg(theme.secondary.opacity(0.55))
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_choice_custom(
                        thread_id,
                        item_ix,
                        card_custom.clone(),
                        req_custom.clone(),
                        q_ix,
                        window,
                        cx,
                    );
                }))
                .child(
                    Icon::new(IconName::Pencil)
                        .size(ICON)
                        .text_color(if custom_open {
                            theme.primary
                        } else {
                            theme.muted_foreground
                        }),
                )
                .child(
                    div()
                        .text_size(TEXT)
                        .text_color(if custom_open {
                            theme.foreground
                        } else {
                            theme.muted_foreground
                        })
                        .child(t("Other…")),
                );
            options_col = options_col.child(other_row);

            if custom_open && let Some(input) = custom_input {
                options_col = options_col.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .pt(px(2.))
                        .child(Input::new(&input).text_size(TEXT)),
                );
            }
        } else if let Some(custom_text) = answer
            .map(|a| a.custom.trim())
            .filter(|s| !s.is_empty())
        {
            options_col = options_col.child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(layout::SPACE_3)
                    .py(px(8.))
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.primary.opacity(0.8))
                    .bg(theme.primary.opacity(0.10))
                    .flex()
                    .items_start()
                    .gap(layout::SPACE_2)
                    .child(
                        div()
                            .flex_none()
                            .mt(px(2.))
                            .child(
                                Icon::new(IconName::Pencil)
                                    .size(ICON)
                                    .text_color(theme.primary),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(TEXT)
                            .line_height(relative(1.5))
                            .text_color(theme.foreground)
                            .child(custom_text.to_string()),
                    ),
            );
        }

        section = section.child(options_col);
        section.into_any_element()
    }
}
