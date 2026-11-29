//! Reusable beginner-friendly concept explainers ("learning tools") used across
//! the Chat context popout, Settings Connect page, and Setup wizard.

use gpui_kit::component::popover::Popover;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{Selectable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, Div, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use crate::theme::Palette;

#[derive(Clone, Copy)]
pub struct ConceptGuide {
    pub title: &'static str,
    pub badge: &'static str,
    pub summary: &'static str,
    pub details: &'static [&'static str],
    pub tip: Option<&'static str>,
}

pub const HARNESS_CONCEPT: ConceptGuide = ConceptGuide {
    title: "What is a harness?",
    badge: "Concept",
    summary: "An agent harness is the app or CLI that wraps an AI model so it can read files, edit code, and run commands for you.",
    details: &[
        "Model vs. harness: the model (e.g. Qwen or Llama) only predicts text. The harness sends your prompt, exposes tools like file editing and shell commands, runs them, and loops the results back.",
        "Built-in vs. external: Chat Mode uses Agent Superviser's built-in Entropy harness. Server Mode lets you connect external harnesses like Pi, OpenCode, Codex CLI, or Claude Code.",
        "Why route through Agent Superviser: every tool call from an external harness passes through the local safety guard, and project-scoped launches keep it inside a sandbox.",
    ],
    tip: Some("Tip: Lightweight harnesses like Pi use ~1k tokens of system prompt, leaving more context for your code on local models."),
};

pub const KV_CACHE_CONCEPT: ConceptGuide = ConceptGuide {
    title: "What is the KV cache?",
    badge: "Performance",
    summary: "The KV (Key–Value) cache stores the model's intermediate calculations for earlier tokens in RAM so it doesn't have to re-read your whole chat from scratch on every turn.",
    details: &[
        "Hit rate: the share of prompt tokens served straight from cache instead of recomputed. Higher hit rates mean much faster replies and less GPU/CPU work.",
        "Newly processed tokens: only the new text since the last turn (your new message or tool output) needs to be computed and appended to the cache.",
        "Why hit rate drops: starting a new chat, compacting history, switching models, or editing an earlier message changes the prompt prefix, so the model recomputes from that point on.",
    ],
    tip: Some("Tip: Keeping one conversation going without switching models mid-chat keeps KV-cache hit rates high (often 80–98%)."),
};

/// Clickable dashed-underlined inline term trigger for [`Popover`], matching the
/// visual language of the clickable shell-command explainer.
pub struct ConceptTermTrigger {
    id: ElementId,
    label: SharedString,
    text_size: Pixels,
    font_weight: FontWeight,
    text_color: Hsla,
    underline_color: Hsla,
    hover_bg: Hsla,
    selected: bool,
}

impl Selectable for ConceptTermTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for ConceptTermTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        div()
            .id(self.id)
            .px(px(2.0))
            .rounded(px(3.0))
            .cursor_pointer()
            .border_b_1()
            .border_dashed()
            .border_color(self.underline_color)
            .text_size(self.text_size)
            .font_weight(self.font_weight)
            .text_color(self.text_color)
            .when(self.selected, move |d| d.bg(hover_bg))
            .hover(move |d| d.bg(hover_bg))
            .child(self.label)
    }
}

/// Renders an inline clickable term with a dashed underline that opens an explainer [`Popover`].
pub fn concept_popover(
    id: impl Into<SharedString>,
    term: impl Into<SharedString>,
    concept: &'static ConceptGuide,
    text_size: Pixels,
    font_weight: FontWeight,
    p: Palette,
) -> impl IntoElement {
    let id_str: SharedString = id.into();
    let pop_id: ElementId = id_str.clone().into();
    let trig_id: ElementId = SharedString::from(format!("{id_str}-trig")).into();
    let trigger = ConceptTermTrigger {
        id: trig_id,
        label: term.into(),
        text_size,
        font_weight,
        text_color: p.accent,
        underline_color: p.accent.opacity(0.75),
        hover_bg: p.chip,
        selected: false,
    };

    // Stop click propagation above Popover so enclosing clickable cards (such as Setup mode cards)
    // don't activate when the user clicks an inline learning-tool term.
    div()
        .id(SharedString::from(format!("{id_str}-wrap")))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(|_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            Popover::new(pop_id)
                .anchor(Anchor::BottomLeft)
                .arrow(true)
                .trigger(trigger)
                .content(move |_, _, _| {
                    v_flex()
                        .w(px(340.0))
                        .gap_2()
                        .child(render_concept_body(concept, p))
                }),
        )
}

/// Renders the structured body of a [`ConceptGuide`] (shared by popovers and inline disclosures).
pub fn render_concept_body(concept: &'static ConceptGuide, p: Palette) -> impl IntoElement {
    v_flex()
        .gap_2()
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(concept.title),
                )
                .child(Tag::secondary().small().child(concept.badge)),
        )
        .child(div().text_xs().text_color(p.text).child(concept.summary))
        .when(!concept.details.is_empty(), |col| {
            col.child(
                v_flex()
                    .gap_1p5()
                    .pl_2()
                    .border_l_2()
                    .border_color(p.line)
                    .children(concept.details.iter().map(|line| {
                        div().text_xs().text_color(p.muted).child(*line)
                    })),
            )
        })
        .when_some(concept.tip, |col, tip| {
            col.child(
                div()
                    .px_2()
                    .py_1()
                    .rounded(px(5.0))
                    .bg(p.accent.opacity(0.10))
                    .text_xs()
                    .text_color(p.text)
                    .child(tip),
            )
        })
}

/// Renders an inline expandable learning card (ideal inside existing popovers such as the
/// Context Window popout where nested popovers could clip or dismiss unexpectedly).
pub fn render_concept_card(concept: &'static ConceptGuide, p: Palette) -> impl IntoElement {
    v_flex()
        .p_2p5()
        .rounded(px(7.0))
        .bg(p.bg)
        .border_1()
        .border_color(p.line)
        .child(render_concept_body(concept, p))
}
