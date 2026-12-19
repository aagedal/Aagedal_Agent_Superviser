//! Top-level Learn view: split-pane interactive concept map (select a term on the left,
//! read its full explanation and connections immediately on the right) plus an interactive
//! shell command & flag explainer.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::{ActiveTheme, ThemeMode};
use gpui_kit::component::{Disableable, Icon, Sizable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext, ClipboardItem, Context, Entity, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Window, div, hsla, point, px,
};
use superviser_backend::explain::{self, TokenKind};

use crate::learn;
use crate::main_window::UNIFIED_TOOLBAR_HEIGHT;
use crate::theme::palette;
use crate::windows::close_settings_overlay;
use crate::{Dismiss, FocusSearch, SelectTab1, SelectTab2};

const MAP_LAYERS: &[(&str, &str, &[&str])] = &[
    (
        "1. Agent, Tools & Safety",
        "Harness, plug-in tools, search, sub-agents & sandbox",
        &[
            "harness",
            "agent-tools",
            "web-search",
            "offline-knowledge",
            "mcp",
            "lsp",
            "subagents",
            "git-source-control",
            "git-worktrees",
            "memory-skills",
            "safety-guard",
            "isolation-modes",
            "decision-judge",
            "allowed-hosts",
            "workspace-trust",
            "persistent-shell",
        ],
    ),
    (
        "2. Working Memory & Reasoning",
        "Tokens, context window, compaction, embeddings & traces",
        &[
            "context-window",
            "compaction",
            "token",
            "embedding",
            "thought",
            "reasoning-guards",
        ],
    ),
    (
        "3. Model, Add-ons & Format",
        "Neural weights, Engram tables, vision & disk formats",
        &[
            "quantization",
            "moe",
            "engram",
            "vision-mmproj",
            "gguf",
            "mlx",
            "splash",
            "moeshift",
            "basalt",
        ],
    ),
    (
        "4. Inference & Engine",
        "Loads weights into unified memory and runs GPU math",
        &["inference", "runtime"],
    ),
    (
        "5. Speed & Long-Context",
        "Prefill vs. decode, KV cache, attention tricks & speculative decoding",
        &[
            "prefill-decode",
            "kv-cache",
            "hybrid-attention",
            "sparse-attention",
            "speculative",
            "ngram",
            "mtp",
            "dspark",
            "dflash",
            "eagle3",
        ],
    ),
];

const EXAMPLE_COMMANDS: &[(&str, &str)] = &[
    ("Git diff", "git diff --staged --stat"),
    ("Ripgrep + pipe", "rg -in \"TODO\" | head -n 20"),
    ("Cargo clippy", "cargo clippy --workspace --all-targets -- -D warnings"),
    ("GitHub CLI", "gh pr view 42 --json title,state"),
    ("Entropy worktree", "entropy --worktree=fix-bug --persistent-shell --sandbox workspace"),
    ("uv / MLX", "uv pip install --upgrade mlx-lm"),
    ("Kiwix offline", "kiwix-serve --address 127.0.0.1 --port 8888 wikipedia.zim"),
    ("find + xargs", "find . -name \"*.rs\" -print0 | xargs -0 wc -l"),
    (
        "llama-server + Engram",
        "llama-server --model qwen4.gguf --ple engram-Q8_0.gguf_file --lazy-mode on --cache-type-k q8_0",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LearnSection {
    Concepts,
    Commands,
}

pub struct LearnView {
    focus_handle: FocusHandle,
    section: LearnSection,
    concept_id: &'static str,
    filter_input: Entity<InputState>,
    cmd_input: Entity<InputState>,
    cached_cmd_tokens: Vec<explain::ExplainedToken>,
    copied_cmd: bool,
    copied_cmd_gen: u64,
    left_scroll: ScrollHandle,
    right_scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl Focusable for LearnView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl LearnView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter concepts…"));
        let cmd_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Type or paste any shell command…")
                .default_value("git diff --staged --stat")
        });
        let filter_sub = cx.subscribe_in(
            &filter_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    let q = this.filter_input.read(cx).value().trim().to_ascii_lowercase();
                    if !q.is_empty() {
                        let matches_concept = |c: &learn::ConceptGuide| {
                            c.short_name.to_ascii_lowercase().contains(&q)
                                || c.title.to_ascii_lowercase().contains(&q)
                                || c.summary.to_ascii_lowercase().contains(&q)
                        };
                        let cur_visible = learn::find_concept(this.concept_id)
                            .is_some_and(matches_concept);
                        if !cur_visible
                            && let Some(first_id) = MAP_LAYERS
                                .iter()
                                .flat_map(|(_, _, ids)| ids.iter())
                                .filter_map(|id| learn::find_concept(id))
                                .find(|c| matches_concept(c))
                                .map(|c| c.id)
                        {
                            this.concept_id = first_id;
                            this.right_scroll.set_offset(point(px(0.0), px(0.0)));
                        }
                    }
                    cx.notify();
                }
            },
        );
        let cmd_sub = cx.subscribe_in(
            &cmd_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    let cmd_val = this.cmd_input.read(cx).value().to_string();
                    this.cached_cmd_tokens = explain::parse_command(&cmd_val);
                    cx.notify();
                }
            },
        );
        let initial_cmd_tokens = explain::parse_command("git diff --staged --stat");

        Self {
            focus_handle,
            section: LearnSection::Concepts,
            concept_id: "harness",
            filter_input,
            cmd_input,
            cached_cmd_tokens: initial_cmd_tokens,
            copied_cmd: false,
            copied_cmd_gen: 0,
            left_scroll: ScrollHandle::new(),
            right_scroll: ScrollHandle::new(),
            _subs: vec![filter_sub, cmd_sub],
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
    }

    fn select_concept(&mut self, id: &'static str, cx: &mut Context<Self>) {
        self.concept_id = id;
        self.section = LearnSection::Concepts;
        self.right_scroll.set_offset(point(px(0.0), px(0.0)));
        cx.notify();
    }
}

impl Render for LearnView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        let selected =
            learn::find_concept(self.concept_id).unwrap_or(&learn::HARNESS_CONCEPT);
        let related_ids = selected.related;
        let query = self.filter_input.read(cx).value().trim().to_ascii_lowercase();
        let cmd_text = if self.section == LearnSection::Commands {
            self.cmd_input.read(cx).value().to_string()
        } else {
            String::new()
        };
        let explained_tokens: &[explain::ExplainedToken] = if self.section == LearnSection::Commands {
            &self.cached_cmd_tokens
        } else {
            &[]
        };
        let explained_count = explained_tokens
            .iter()
            .filter(|t| t.explanation.is_some())
            .count();

        h_flex()
            .id("learn-view-root")
            .size_full()
            .bg(p.bg)
            .text_color(p.text)
            .track_focus(&self.focus_handle)
            .key_context("LearnWindow")
            .on_action(cx.listener(|this, _: &SelectTab1, window, cx| {
                this.section = LearnSection::Concepts;
                this.right_scroll.set_offset(point(px(0.0), px(0.0)));
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &SelectTab2, window, cx| {
                this.section = LearnSection::Commands;
                this.right_scroll.set_offset(point(px(0.0), px(0.0)));
                this.cmd_input.update(cx, |s, cx| s.focus(window, cx));
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                match this.section {
                    LearnSection::Concepts => {
                        this.filter_input.update(cx, |s, cx| s.focus(window, cx));
                    }
                    LearnSection::Commands => {
                        this.cmd_input.update(cx, |s, cx| s.focus(window, cx));
                    }
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                if this.section == LearnSection::Concepts
                    && !this.filter_input.read(cx).value().trim().is_empty()
                {
                    this.filter_input
                        .update(cx, |s, cx| s.set_value("", window, cx));
                    this.focus_handle.focus(window, cx);
                    cx.notify();
                } else if (this.section == LearnSection::Concepts
                    && this.filter_input.read(cx).focus_handle(cx).is_focused(window))
                    || (this.section == LearnSection::Commands
                        && this.cmd_input.read(cx).focus_handle(cx).is_focused(window))
                {
                    this.focus_handle.focus(window, cx);
                    cx.notify();
                } else {
                    close_settings_overlay(cx);
                }
            }))
            // Left pane: full-height recessed sidebar with concept stack (top mode switcher lives
            // in MainWindow's full-width draggable TitleBar so labels never clip).
            .child(
                v_flex()
                    .w(px(312.0))
                    .flex_shrink_0()
                    .h_full()
                    // Left controls: section switcher + optional concept filter
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .px_3()
                            .pt_1()
                            .pb_2()
                            .gap_2()
                            .child(
                                h_flex()
                                    .w_full()
                                    .p(px(2.0))
                                    .gap(px(2.0))
                                    .rounded(crate::design::radius::MD)
                                    .bg(if is_dark { p.bg } else { p.chip })
                                    .border_1()
                                    .border_color(p.line.opacity(0.85))
                                    .child(
                                        h_flex()
                                            .id("learn-sec-concepts")
                                            .flex_1()
                                            .h(px(24.0))
                                            .justify_center()
                                            .items_center()
                                            .gap_1p5()
                                            .rounded(crate::design::radius::SM)
                                            .cursor_pointer()
                                            .bg(if self.section == LearnSection::Concepts {
                                                if is_dark { p.surface_subtle } else { p.panel }
                                            } else {
                                                hsla(0.0, 0.0, 0.0, 0.0)
                                            })
                                            .when(self.section == LearnSection::Concepts, |el| {
                                                el.border_1().border_color(p.line)
                                            })
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(if self.section == LearnSection::Concepts {
                                                p.text
                                            } else {
                                                p.muted
                                            })
                                            .when(self.section != LearnSection::Concepts, |el| {
                                                el.hover(|d| d.bg(p.hover).text_color(p.text))
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.section = LearnSection::Concepts;
                                                this.right_scroll.set_offset(point(px(0.0), px(0.0)));
                                                cx.notify();
                                            }))
                                            .child(
                                                Icon::new(IconName::BookOpen)
                                                    .size(px(12.0)),
                                            )
                                            .child("Concept map"),
                                    )
                                    .child(
                                        h_flex()
                                            .id("learn-sec-commands")
                                            .flex_1()
                                            .h(px(24.0))
                                            .justify_center()
                                            .items_center()
                                            .gap_1p5()
                                            .rounded(crate::design::radius::SM)
                                            .cursor_pointer()
                                            .bg(if self.section == LearnSection::Commands {
                                                if is_dark { p.surface_subtle } else { p.panel }
                                            } else {
                                                hsla(0.0, 0.0, 0.0, 0.0)
                                            })
                                            .when(self.section == LearnSection::Commands, |el| {
                                                el.border_1().border_color(p.line)
                                            })
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(if self.section == LearnSection::Commands {
                                                p.text
                                            } else {
                                                p.muted
                                            })
                                            .when(self.section != LearnSection::Commands, |el| {
                                                el.hover(|d| d.bg(p.hover).text_color(p.text))
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.section = LearnSection::Commands;
                                                this.right_scroll.set_offset(point(px(0.0), px(0.0)));
                                                this.cmd_input
                                                    .update(cx, |s, cx| s.focus(window, cx));
                                                cx.notify();
                                            }))
                                            .child(
                                                Icon::new(IconName::Terminal)
                                                    .size(px(12.0)),
                                            )
                                            .child("Command explainer"),
                                    ),
                            )
                            .when(self.section == LearnSection::Concepts, |col| {
                                col.child(
                                    h_flex()
                                        .gap_1()
                                        .items_center()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .child(Input::new(&self.filter_input).small()),
                                        )
                                        .when(!query.is_empty(), |row| {
                                            row.child(
                                                Button::new("learn-filter-clear")
                                                    .xsmall()
                                                    .ghost()
                                                    .icon(IconName::Close)
                                                    .tooltip("Clear filter")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.filter_input.update(cx, |s, cx| {
                                                            s.set_value("", window, cx);
                                                            s.focus(window, cx);
                                                        });
                                                        cx.notify();
                                                    })),
                                            )
                                        }),
                                )
                            }),
                    )
                    // Scrollable left list (connected concept layers OR example commands)
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(
                                div()
                                    .id("learn-left-scroll")
                                    .track_scroll(&self.left_scroll)
                                    .size_full()
                                    .overflow_y_scroll()
                                    .px_3()
                                    .pb_4()
                                    .child(match self.section {
                                        LearnSection::Concepts => {
                                            let mut layers: Vec<gpui_kit::AnyElement> = Vec::new();
                                            for (title, subtitle, ids) in MAP_LAYERS {
                                                let matching: Vec<&'static learn::ConceptGuide> =
                                                    ids.iter()
                                                        .filter_map(|id| learn::find_concept(id))
                                                        .filter(|c| {
                                                            query.is_empty()
                                                                || c.short_name
                                                                    .to_ascii_lowercase()
                                                                    .contains(&query)
                                                                || c.title
                                                                    .to_ascii_lowercase()
                                                                    .contains(&query)
                                                                || c.summary
                                                                    .to_ascii_lowercase()
                                                                    .contains(&query)
                                                        })
                                                        .collect();
                                                if matching.is_empty() {
                                                    continue;
                                                }
                                                let show_arrow = !layers.is_empty() && query.is_empty();
                                                layers.push(
                                                    v_flex()
                                                        .w_full()
                                                        .gap_1()
                                                        .when(show_arrow, |col| {
                                                            col.child(
                                                                div()
                                                                    .pl_2p5()
                                                                    .py(px(1.0))
                                                                    .text_xs()
                                                                    .text_color(p.muted.opacity(0.6))
                                                                    .child("↓"),
                                                            )
                                                        })
                                                        .when(!show_arrow && !layers.is_empty(), |col| {
                                                            col.mt_2()
                                                        })
                                                        .child(
                                                            v_flex()
                                                                .p_2p5()
                                                                .gap_1p5()
                                                                .rounded(crate::design::radius::MD)
                                                                .bg(if is_dark {
                                                                    p.surface_subtle.opacity(0.55)
                                                                } else {
                                                                    p.panel.opacity(0.7)
                                                                })
                                                                .border_1()
                                                                .border_color(p.line.opacity(0.65))
                                                                .child(
                                                                    v_flex()
                                                                        .gap(px(1.0))
                                                                        .child(
                                                                            div()
                                                                                .text_xs()
                                                                                .font_weight(
                                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(p.text)
                                                                                .child(*title),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .text_size(px(10.5))
                                                                                .text_color(p.muted)
                                                                                .child(*subtitle),
                                                                        ),
                                                                )
                                                                .child(
                                                                    h_flex()
                                                                        .flex_wrap()
                                                                        .gap_1()
                                                                        .children(
                                                                            matching.into_iter().map(
                                                                                |concept| {
                                                                                    let cid = concept.id;
                                                                                    let is_sel =
                                                                                        cid == selected.id;
                                                                                    let is_rel =
                                                                                        related_ids
                                                                                            .contains(&cid);
                                                                                    let (
                                                                                        bg,
                                                                                        border,
                                                                                        text_col,
                                                                                    ) = if is_sel {
                                                                                        (
                                                                                            p.accent,
                                                                                            p.accent,
                                                                                            p.accent_text,
                                                                                        )
                                                                                    } else if is_rel {
                                                                                        (
                                                                                            p.good.opacity(0.14),
                                                                                            p.good.opacity(0.65),
                                                                                            p.good,
                                                                                        )
                                                                                    } else {
                                                                                        (
                                                                                            p.chip,
                                                                                            p.line.opacity(0.8),
                                                                                            p.text.opacity(0.9),
                                                                                        )
                                                                                    };
                                                                                    div()
                                                                                        .id(SharedString::from(
                                                                                            format!(
                                                                                                "learn-node-{cid}"
                                                                                            ),
                                                                                        ))
                                                                                        .cursor_pointer()
                                                                                        .px_2()
                                                                                        .py(px(3.0))
                                                                                        .rounded(
                                                                                            crate::design::radius::SM,
                                                                                        )
                                                                                        .bg(bg)
                                                                                        .border_1()
                                                                                        .border_color(
                                                                                            border,
                                                                                        )
                                                                                        .text_size(px(11.5))
                                                                                        .font_weight(
                                                                                            if is_sel
                                                                                                || is_rel
                                                                                            {
                                                                                                gpui_kit::FontWeight::SEMIBOLD
                                                                                            } else {
                                                                                                gpui_kit::FontWeight::MEDIUM
                                                                                            },
                                                                                        )
                                                                                        .text_color(
                                                                                            text_col,
                                                                                        )
                                                                                        .when(!is_sel, |d| {
                                                                                            d.hover(|s| {
                                                                                                s.border_color(
                                                                                                    p.accent,
                                                                                                )
                                                                                            })
                                                                                        })
                                                                                        .on_click(cx.listener(
                                                                                            move |this, _, _, cx| {
                                                                                                this.select_concept(
                                                                                                    cid,
                                                                                                    cx,
                                                                                                );
                                                                                            },
                                                                                        ))
                                                                                        .child(
                                                                                            concept.short_name,
                                                                                        )
                                                                                },
                                                                            ),
                                                                        ),
                                                                ),
                                                        )
                                                        .into_any_element(),
                                                );
                                            }
                                            if layers.is_empty() {
                                                div()
                                                    .px_2()
                                                    .py_4()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child("No concepts match that filter.")
                                                    .into_any_element()
                                            } else {
                                                v_flex()
                                                    .w_full()
                                                    .children(layers)
                                                    .into_any_element()
                                            }
                                        }
                                        LearnSection::Commands => v_flex()
                                            .w_full()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .px_1()
                                                    .pb_1()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.muted)
                                                    .child("EXAMPLE COMMANDS"),
                                            )
                                            .children(EXAMPLE_COMMANDS.iter().enumerate().map(
                                                |(i, (label, cmd))| {
                                                    let cmd_str = (*cmd).to_string();
                                                    let active = cmd_text.trim() == *cmd;
                                                    v_flex()
                                                        .id(("learn-cmd-ex", i))
                                                        .w_full()
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .cursor_pointer()
                                                        .px_2p5()
                                                        .py_2()
                                                        .gap_0p5()
                                                        .rounded(crate::design::radius::MD)
                                                        .when(active, |d| d.bg(p.selected))
                                                        .hover(|d| d.bg(p.hover))
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.cmd_input.update(cx, |s, cx| {
                                                                    s.set_value(
                                                                        cmd_str.clone(),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                });
                                                                this.cached_cmd_tokens =
                                                                    explain::parse_command(&cmd_str);
                                                                this.right_scroll.set_offset(
                                                                    point(px(0.0), px(0.0)),
                                                                );
                                                                cx.notify();
                                                            },
                                                        ))
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(p.text)
                                                                .child(*label),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(10.5))
                                                                .font_family(crate::design::font::MONO)
                                                                .text_color(p.muted)
                                                                .truncate()
                                                                .child(*cmd),
                                                        )
                                                },
                                            ))
                                            .into_any_element(),
                                    }),
                            )
                            .vertical_scrollbar(&self.left_scroll),
                    ),
            )
            // Right pane: elevated paper plane showing selected term's description immediately
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .min_h_0()
                    .bg(p.panel)
                    .rounded_tl(crate::design::radius::MD)
                    .border_t_1()
                    .border_color(p.line.opacity(0.6))
                    .shadow(crate::design::shadow::plane(is_dark))
                    // Concept header bar
                    .child(
                        h_flex()
                            .id("learn-content-header")
                            .w_full()
                            .h(px(UNIFIED_TOOLBAR_HEIGHT))
                            .flex_shrink_0()
                            .px_6()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .bg(p.panel)
                            .rounded_tl(crate::design::radius::MD)
                            .border_b_1()
                            .border_color(p.line.opacity(0.6))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child(match self.section {
                                                LearnSection::Concepts => selected.short_name,
                                                LearnSection::Commands => {
                                                    "Shell command & flag explainer"
                                                }
                                            }),
                                    )
                                    .when(self.section == LearnSection::Concepts, |row| {
                                        row.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child(selected.category.label()),
                                        )
                                    }),
                            )
                            .child(match self.section {
                                LearnSection::Concepts => h_flex()
                                    .flex_shrink_0()
                                    .gap_3()
                                    .items_center()
                                    .text_size(px(11.0))
                                    .text_color(p.muted)
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                div()
                                                    .size(px(7.0))
                                                    .rounded_full()
                                                    .bg(p.accent),
                                            )
                                            .child("Selected"),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                div()
                                                    .size(px(7.0))
                                                    .rounded_full()
                                                    .bg(p.good),
                                            )
                                            .child("Connected"),
                                    )
                                    .into_any_element(),
                                LearnSection::Commands => div()
                                    .flex_shrink_0()
                                    .child(
                                        Tag::secondary().small().child(format!(
                                            "{explained_count} {} explained",
                                            if explained_count == 1 { "token" } else { "tokens" }
                                        )),
                                    )
                                    .into_any_element(),
                            }),
                    )
                    // Independently scrollable detail content
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(
                                div()
                                    .id("learn-right-scroll")
                                    .track_scroll(&self.right_scroll)
                                    .size_full()
                                    .overflow_y_scroll()
                                    .child(
                                        v_flex()
                                            .w_full()
                                            .max_w(px(720.0))
                                            .mx_auto()
                                            .px_8()
                                            .py_6()
                                            .gap_5()
                                            .child(match self.section {
                                                LearnSection::Concepts => v_flex()
                                                    .w_full()
                                                    .gap_4()
                                                    .child(learn::render_concept_body(selected, p))
                                                    .when(!selected.related.is_empty(), |col| {
                                                        col.child(
                                                            v_flex()
                                                                .pt_4()
                                                                .gap_2()
                                                                .border_t_1()
                                                                .border_color(p.line.opacity(0.75))
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .font_weight(
                                                                            gpui_kit::FontWeight::SEMIBOLD,
                                                                        )
                                                                        .text_color(p.muted)
                                                                        .child("CONNECTS DIRECTLY TO"),
                                                                )
                                                                .child(
                                                                    h_flex()
                                                                        .flex_wrap()
                                                                        .gap_1p5()
                                                                        .children(
                                                                            selected.related.iter().filter_map(
                                                                                |rel_id| {
                                                                                    let rel = learn::find_concept(
                                                                                        rel_id,
                                                                                    )?;
                                                                                    let rid = rel.id;
                                                                                    Some(
                                                                                        Button::new(SharedString::from(
                                                                                            format!("learn-rel-{rid}"),
                                                                                        ))
                                                                                        .small()
                                                                                        .label(format!(
                                                                                            "{} →",
                                                                                            rel.short_name
                                                                                        ))
                                                                                        .on_click(cx.listener(
                                                                                            move |this, _, _, cx| {
                                                                                                this.select_concept(
                                                                                                    rid,
                                                                                                    cx,
                                                                                                );
                                                                                            },
                                                                                        )),
                                                                                    )
                                                                                },
                                                                            ),
                                                                        ),
                                                                ),
                                                        )
                                                    })
                                                    .into_any_element(),
                                                LearnSection::Commands => v_flex()
                                                    .w_full()
                                                    .gap_3()
                                                    .child(
                                                        div().text_xs().text_color(p.muted).child(
                                                            "Paste any terminal command or pick an example on the left to break down its commands, nested subcommands, bundled flags, and shell operators. You can also click any shell token directly inside Chat.",
                                                        ),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .w_full()
                                                            .items_center()
                                                            .gap_1p5()
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .child(Input::new(&self.cmd_input)),
                                                            )
                                                            .child(
                                                                Button::new("learn-cmd-copy")
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(if self.copied_cmd {
                                                                        IconName::Check
                                                                    } else {
                                                                        IconName::Copy
                                                                    })
                                                                    .disabled(cmd_text.trim().is_empty())
                                                                    .tooltip(if self.copied_cmd {
                                                                        "Copied!"
                                                                    } else {
                                                                        "Copy command"
                                                                    })
                                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                                        let text = this.cmd_input.read(cx).value().to_string();
                                                                        if !text.trim().is_empty() {
                                                                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                                                                            this.copied_cmd = true;
                                                                            this.copied_cmd_gen = this.copied_cmd_gen.wrapping_add(1);
                                                                            let req_gen = this.copied_cmd_gen;
                                                                            cx.notify();
                                                                            cx.spawn(async move |this, cx| {
                                                                                cx.background_executor()
                                                                                    .timer(std::time::Duration::from_secs(2))
                                                                                    .await;
                                                                                let _ = this.update(cx, |this, cx| {
                                                                                    if this.copied_cmd_gen == req_gen {
                                                                                        this.copied_cmd = false;
                                                                                        cx.notify();
                                                                                    }
                                                                                });
                                                                            })
                                                                            .detach();
                                                                        }
                                                                    })),
                                                            )
                                                            .child(
                                                                Button::new("learn-cmd-clear")
                                                                    .ghost()
                                                                    .small()
                                                                    .icon(IconName::Close)
                                                                    .disabled(cmd_text.is_empty())
                                                                    .tooltip("Clear command")
                                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                                        this.cmd_input.update(cx, |s, cx| {
                                                                            s.set_value("", window, cx);
                                                                            s.focus(window, cx);
                                                                        });
                                                                        this.cached_cmd_tokens.clear();
                                                                        cx.notify();
                                                                    })),
                                                            ),
                                                    )
                                                    .when(!explained_tokens.is_empty(), |col| {
                                                        col.child(
                                                            h_flex()
                                                                .flex_wrap()
                                                                .gap_1()
                                                                .p_2p5()
                                                                .rounded(crate::design::radius::MD)
                                                                .bg(p.surface_subtle)
                                                                .border_1()
                                                                .border_color(p.line.opacity(0.75))
                                                                .children(explained_tokens.iter().map(
                                                                    |tok| {
                                                                        let (bg, col) = match tok.kind {
                                                                            TokenKind::Command => (
                                                                                p.accent.opacity(0.15),
                                                                                p.accent,
                                                                            ),
                                                                            TokenKind::Subcommand => (
                                                                                p.good.opacity(0.15),
                                                                                p.good,
                                                                            ),
                                                                            TokenKind::Flag => {
                                                                                if tok
                                                                                    .explanation
                                                                                    .as_ref()
                                                                                    .and_then(|e| {
                                                                                        e.note.as_ref()
                                                                                    })
                                                                                    .is_some()
                                                                                {
                                                                                    (
                                                                                        p.warn.opacity(
                                                                                            0.16,
                                                                                        ),
                                                                                        p.warn,
                                                                                    )
                                                                                } else {
                                                                                    (p.chip, p.text)
                                                                                }
                                                                            }
                                                                            TokenKind::Operator => (
                                                                                p.warn.opacity(0.14),
                                                                                p.warn,
                                                                            ),
                                                                            TokenKind::Arg => (
                                                                                p.panel, p.muted,
                                                                            ),
                                                                        };
                                                                        div()
                                                                            .px_1p5()
                                                                            .py(px(2.0))
                                                                            .rounded(
                                                                                crate::design::radius::XS,
                                                                            )
                                                                            .bg(bg)
                                                                            .font_family(crate::design::font::MONO)
                                                                            .text_xs()
                                                                            .font_weight(
                                                                                if tok.kind
                                                                                    == TokenKind::Arg
                                                                                {
                                                                                    gpui_kit::FontWeight::NORMAL
                                                                                } else {
                                                                                    gpui_kit::FontWeight::SEMIBOLD
                                                                                },
                                                                            )
                                                                            .text_color(col)
                                                                            .child(tok.text.clone())
                                                                    },
                                                                )),
                                                        )
                                                    })
                                                    .child(if explained_count == 0 {
                                                        let is_empty = cmd_text.trim().is_empty();
                                                        v_flex()
                                                            .p_4()
                                                            .gap_1()
                                                            .rounded(crate::design::radius::MD)
                                                            .bg(p.surface_subtle)
                                                            .border_1()
                                                            .border_color(p.line.opacity(0.75))
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .font_weight(
                                                                        gpui_kit::FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(p.text)
                                                                    .child(if is_empty {
                                                                        "Enter a shell command to explain"
                                                                    } else {
                                                                        "No recognized commands or flags"
                                                                    }),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.muted)
                                                                    .child(if is_empty {
                                                                        "Type or paste a command above, or pick an example on the left to inspect its commands, flags, and shell operators."
                                                                    } else {
                                                                        "No built-in explanations matched this input. Try common CLI tools like git, rg, cargo, gh, find, or pick an example on the left."
                                                                    }),
                                                            )
                                                            .into_any_element()
                                                    } else {
                                                        v_flex()
                                                            .gap_2()
                                                            .children(
                                                                explained_tokens
                                                                    .iter()
                                                                    .filter_map(|tok| {
                                                                        let exp = tok.explanation.clone()?;
                                                                        Some(
                                                                            v_flex()
                                                                                .p_3()
                                                                                .gap_1()
                                                                                .rounded(
                                                                                    crate::design::radius::MD,
                                                                                )
                                                                                .bg(p.surface_subtle)
                                                                                .border_1()
                                                                                .border_color(
                                                                                    p.line
                                                                                        .opacity(0.75),
                                                                                )
                                                                                .child(
                                                                                    h_flex()
                                                                                        .gap_2()
                                                                                        .items_center()
                                                                                        .flex_wrap()
                                                                                        .child(
                                                                                            div()
                                                                                                .text_xs()
                                                                                                .font_weight(
                                                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                                                )
                                                                                                .text_color(
                                                                                                    p.text,
                                                                                                )
                                                                                                .child(
                                                                                                    exp.title,
                                                                                                ),
                                                                                        )
                                                                                        .child(
                                                                                            Tag::secondary()
                                                                                                .small()
                                                                                                .child(
                                                                                                    tok.kind
                                                                                                        .label(),
                                                                                                ),
                                                                                        ),
                                                                                )
                                                                                .child(
                                                                                    div()
                                                                                        .text_xs()
                                                                                        .text_color(
                                                                                            p.muted,
                                                                                        )
                                                                                        .child(
                                                                                            exp.summary,
                                                                                        ),
                                                                                )
                                                                                .when(
                                                                                    !exp.details
                                                                                        .is_empty(),
                                                                                    |box_| {
                                                                                        box_.child(
                                                                                            v_flex()
                                                                                                .pl_2p5()
                                                                                                .gap_0p5()
                                                                                                .border_l_2()
                                                                                                .border_color(
                                                                                                    p.line,
                                                                                                )
                                                                                                .children(
                                                                                                    exp.details
                                                                                                        .into_iter()
                                                                                                        .map(|line| {
                                                                                                            div()
                                                                                                                .text_size(px(11.0))
                                                                                                                .text_color(p.muted)
                                                                                                                .child(line)
                                                                                                        }),
                                                                                                ),
                                                                                        )
                                                                                    },
                                                                                )
                                                                                .when_some(
                                                                                    exp.note,
                                                                                    |box_, note| {
                                                                                        box_.child(
                                                                                            div()
                                                                                                .text_size(
                                                                                                    px(11.0),
                                                                                                )
                                                                                                .text_color(
                                                                                                    p.warn,
                                                                                                )
                                                                                                .child(format!(
                                                                                                    "Note: {note}"
                                                                                                )),
                                                                                        )
                                                                                    },
                                                                                ),
                                                                        )
                                                                    }),
                                                            )
                                                            .into_any_element()
                                                    })
                                                    .into_any_element(),
                                            }),
                                    ),
                            )
                            .vertical_scrollbar(&self.right_scroll),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concept_map_covers_every_concept_in_catalog() {
        let mut mapped = std::collections::HashSet::new();
        for (_, _, ids) in MAP_LAYERS {
            for id in *ids {
                assert!(
                    learn::find_concept(id).is_some(),
                    "MAP_LAYERS references unknown concept `{id}`"
                );
                assert!(mapped.insert(*id), "duplicate concept `{id}` in MAP_LAYERS");
            }
        }
        for concept in learn::ALL_CONCEPTS {
            assert!(
                mapped.contains(concept.id),
                "concept `{}` is missing from MAP_LAYERS",
                concept.id
            );
        }
    }
}
