//! Settings → Learn tab: visual map of how local AI concepts connect (harness, inference,
//! tokens, embeddings, context window, quantization, MoE, GGUF, MLX, inference engines/runtimes,
//! KV cache, hybrid & sparse attention, speculative decoding — n-gram, MTP, DSpark, DFlash,
//! Eagle-3) plus an interactive shell command explorer.

use gpui_kit::SharedString;
use superviser_backend::explain::{self, TokenKind};

use crate::learn::{self, ConceptCategory, ConceptGuide};

use super::*;

const MAP_LAYERS: &[(&str, &str, &[&str])] = &[
    (
        "1. Agent, Tools & Safety",
        "Your harness, plug-in tools, web & offline search, sub-agents, and sandbox boundaries",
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
        "Tokens, context window, pruning/compaction, embeddings, reasoning traces, and loop guards",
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
        "How neural weights, Engram lookup tables, and vision projectors are packaged on disk",
        &[
            "quantization",
            "moe",
            "engram",
            "vision-mmproj",
            "gguf",
            "mlx",
        ],
    ),
    (
        "4. Inference & Engine",
        "Loads weights into RAM / unified memory and runs GPU math to generate tokens",
        &["inference", "runtime"],
    ),
    (
        "5. Speed & Long-Context Accelerators",
        "Reuses past work, trims attention cost, and drafts ahead without changing output",
        &[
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
    ("llama-server + Engram", "llama-server --model qwen4.gguf --ple engram-Q8_0.gguf_file --lazy-mode on --cache-type-k q8_0"),
];

impl SettingsWindow {
    pub(super) fn render_learn_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        let selected = learn::find_concept(self.learn_concept_id)
            .unwrap_or(&learn::HARNESS_CONCEPT);
        let related_ids = selected.related;
        let active_category = self.learn_category;

        let filtered_concepts: Vec<&'static ConceptGuide> = learn::ALL_CONCEPTS
            .iter()
            .copied()
            .filter(|c| active_category.is_none_or(|cat| c.category == cat))
            .collect();

        let cmd_text = self.learn_cmd_input.read(cx).value().to_string();
        let explained_tokens = explain::parse_command(&cmd_text);
        let explained_count = explained_tokens
            .iter()
            .filter(|t| t.explanation.is_some())
            .count();

        v_flex()
            .gap_4()
            // Title
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("How local AI fits together"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(p.muted)
                            .child("Click any piece in the stack below to see what it does and which other concepts connect directly to it."),
                    ),
            )
            // Section 1: Interactive Concept Map
            .child(
                v_flex()
                    .p_3()
                    .gap_2p5()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.muted)
                                    .child("CONCEPT MAP · FROM PROMPT TO METAL GPU"),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .text_size(px(10.5))
                                    .text_color(p.muted)
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .items_center()
                                            .child(
                                                div()
                                                    .w(px(8.0))
                                                    .h(px(8.0))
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
                                                    .w(px(8.0))
                                                    .h(px(8.0))
                                                    .rounded_full()
                                                    .bg(p.good),
                                            )
                                            .child("Directly related"),
                                    ),
                            ),
                    )
                    .children(MAP_LAYERS.iter().enumerate().map(|(layer_ix, (title, subtitle, ids))| {
                        v_flex()
                            .gap_1p5()
                            .when(layer_ix > 0, |col| {
                                col.child(
                                    div()
                                        .pl_3()
                                        .text_xs()
                                        .text_color(p.muted.opacity(0.75))
                                        .child("↓"),
                                )
                            })
                            .child(
                                v_flex()
                                    .p_2p5()
                                    .gap_2()
                                    .rounded(px(8.0))
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.line)
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .items_baseline()
                                            .gap_2()
                                            .flex_wrap()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child(*title),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(p.muted)
                                                    .child(*subtitle),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_wrap()
                                            .gap_1p5()
                                            .children(ids.iter().filter_map(|id| {
                                                let concept = learn::find_concept(id)?;
                                                let cid = concept.id;
                                                let is_selected = cid == selected.id;
                                                let is_related = related_ids.contains(&cid);
                                                let (bg, border, text_col) = if is_selected {
                                                    (p.accent.opacity(0.18), p.accent, p.accent)
                                                } else if is_related {
                                                    (p.good.opacity(0.14), p.good.opacity(0.75), p.good)
                                                } else {
                                                    (p.chip, p.line, p.text)
                                                };
                                                Some(
                                                    div()
                                                        .id(SharedString::from(format!("learn-node-{cid}")))
                                                        .cursor_pointer()
                                                        .px_2p5()
                                                        .py_1()
                                                        .rounded(px(6.0))
                                                        .bg(bg)
                                                        .border_1()
                                                        .border_color(border)
                                                        .text_xs()
                                                        .font_weight(if is_selected || is_related {
                                                            gpui_kit::FontWeight::SEMIBOLD
                                                        } else {
                                                            gpui_kit::FontWeight::MEDIUM
                                                        })
                                                        .text_color(text_col)
                                                        .hover(|d| d.border_color(p.accent))
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.learn_concept_id = cid;
                                                            cx.notify();
                                                        }))
                                                        .child(concept.short_name),
                                                )
                                            })),
                                    ),
                            )
                    })),
            )
            // Section 2: Selected Concept Spotlight Card
            .child(
                v_flex()
                    .p_4()
                    .gap_2p5()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.accent.opacity(0.55))
                    .child(learn::render_concept_body(selected, p))
                    .when(!selected.related.is_empty(), |card| {
                        card.child(
                            h_flex()
                                .pt_2()
                                .border_t_1()
                                .border_color(p.line)
                                .flex_wrap()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(p.muted)
                                        .child("Connects to:"),
                                )
                                .children(selected.related.iter().filter_map(|rel_id| {
                                    let rel = learn::find_concept(rel_id)?;
                                    let rid = rel.id;
                                    Some(
                                        Button::new(SharedString::from(format!("learn-rel-{rid}")))
                                            .small()
                                            .label(format!("{} →", rel.short_name))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.learn_concept_id = rid;
                                                cx.notify();
                                            })),
                                    )
                                })),
                        )
                    }),
            )
            // Section 3: Collapsible full glossary (keeps the map, spotlight, and command explainer focused)
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .id("toggle-learn-glossary")
                            .cursor_pointer()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .rounded(px(10.0))
                            .bg(p.panel)
                            .border_1()
                            .border_color(p.line)
                            .hover(|d| d.bg(p.chip.opacity(0.6)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_learn_glossary = !this.show_learn_glossary;
                                cx.notify();
                            }))
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        Icon::new(if self.show_learn_glossary {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .size(px(13.0))
                                        .text_color(p.muted),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child(format!(
                                                "Browse full glossary ({} concepts)",
                                                learn::ALL_CONCEPTS.len()
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(if self.show_learn_glossary {
                                        "Hide list"
                                    } else {
                                        "Filter by category"
                                    }),
                            ),
                    )
                    .when(self.show_learn_glossary, |sec| {
                        sec.child(
                            h_flex()
                                .flex_wrap()
                                .gap_1()
                                .child(
                                    Button::new("learn-cat-all")
                                        .xsmall()
                                        .when(active_category.is_none(), |b| b.primary())
                                        .label("All")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.learn_category = None;
                                            cx.notify();
                                        })),
                                )
                                .children(ConceptCategory::ALL.iter().copied().enumerate().map(
                                    |(i, cat)| {
                                        let is_active = active_category == Some(cat);
                                        Button::new(("learn-cat", i))
                                            .xsmall()
                                            .when(is_active, |b| b.primary())
                                            .label(cat.label())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.learn_category = Some(cat);
                                                cx.notify();
                                            }))
                                    },
                                )),
                        )
                        .child(
                            v_flex()
                                .gap_1p5()
                                .children(filtered_concepts.into_iter().map(|concept| {
                                    let cid = concept.id;
                                    let is_selected = cid == selected.id;
                                    h_flex()
                                        .id(SharedString::from(format!("learn-row-{cid}")))
                                        .cursor_pointer()
                                        .p_2p5()
                                        .gap_3()
                                        .items_start()
                                        .justify_between()
                                        .rounded(px(8.0))
                                        .bg(if is_selected {
                                            p.accent.opacity(0.10)
                                        } else {
                                            p.panel
                                        })
                                        .border_1()
                                        .border_color(if is_selected { p.accent } else { p.line })
                                        .hover(|d| d.border_color(p.accent.opacity(0.75)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.learn_concept_id = cid;
                                            cx.notify();
                                        }))
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_0p5()
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::SEMIBOLD,
                                                                )
                                                                .text_color(p.text)
                                                                .child(concept.short_name),
                                                        )
                                                        .child(
                                                            Tag::secondary()
                                                                .small()
                                                                .child(concept.badge),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(10.5))
                                                                .text_color(p.muted)
                                                                .child(concept.category.label()),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child(concept.summary),
                                                ),
                                        )
                                })),
                        )
                    }),
            )
            // Section 4: Interactive Shell Command & Flag Explorer
            .child(
                v_flex()
                    .p_3()
                    .gap_2p5()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .child("Shell command & flag explainer"),
                                    )
                                    .child(
                                        Tag::secondary().small().child(format!(
                                            "{explained_count} {} explained",
                                            if explained_count == 1 { "token" } else { "tokens" }
                                        )),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("Paste any terminal command or pick an example below to break down its commands, nested subcommands, bundled flags, and shell operators. You can also click any shell command token directly inside Chat."),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_1()
                            .children(EXAMPLE_COMMANDS.iter().enumerate().map(|(i, (label, cmd))| {
                                let cmd_str = (*cmd).to_string();
                                Button::new(("learn-cmd-ex", i))
                                    .xsmall()
                                    .label(*label)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.learn_cmd_input.update(cx, |s, cx| {
                                            s.set_value(cmd_str.clone(), window, cx);
                                        });
                                        cx.notify();
                                    }))
                            })),
                    )
                    .child(Input::new(&self.learn_cmd_input).small())
                    // Token pills preview
                    .when(!explained_tokens.is_empty(), |card| {
                        card.child(
                            h_flex()
                                .flex_wrap()
                                .gap_1()
                                .p_2()
                                .rounded(px(7.0))
                                .bg(p.bg)
                                .border_1()
                                .border_color(p.line)
                                .children(explained_tokens.iter().map(|tok| {
                                    let (bg, col) = match tok.kind {
                                        TokenKind::Command => (p.accent.opacity(0.16), p.accent),
                                        TokenKind::Subcommand => (p.good.opacity(0.16), p.good),
                                        TokenKind::Flag => {
                                            if tok.explanation.as_ref().and_then(|e| e.note.as_ref()).is_some() {
                                                (p.warn.opacity(0.18), p.warn)
                                            } else {
                                                (p.chip, p.text)
                                            }
                                        }
                                        TokenKind::Operator => (p.warn.opacity(0.14), p.warn),
                                        TokenKind::Arg => (p.panel, p.muted),
                                    };
                                    div()
                                        .px_1p5()
                                        .py(px(2.0))
                                        .rounded(px(4.0))
                                        .bg(bg)
                                        .text_xs()
                                        .font_weight(if tok.kind == TokenKind::Arg {
                                            gpui_kit::FontWeight::NORMAL
                                        } else {
                                            gpui_kit::FontWeight::SEMIBOLD
                                        })
                                        .text_color(col)
                                        .child(tok.text.clone())
                                })),
                        )
                    })
                    // Per-token plain-English breakdown
                    .child(
                        v_flex()
                            .gap_1p5()
                            .children(explained_tokens.into_iter().filter_map(|tok| {
                                let exp = tok.explanation?;
                                Some(
                                    v_flex()
                                        .p_2()
                                        .gap_1()
                                        .rounded(px(6.0))
                                        .bg(p.bg)
                                        .border_1()
                                        .border_color(p.line)
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .flex_wrap()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                        .text_color(p.text)
                                                        .child(exp.title),
                                                )
                                                .child(Tag::secondary().small().child(tok.kind.label())),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child(exp.summary),
                                        )
                                        .when(!exp.details.is_empty(), |box_| {
                                            box_.child(
                                                v_flex()
                                                    .pl_2()
                                                    .gap_0p5()
                                                    .border_l_2()
                                                    .border_color(p.line)
                                                    .children(exp.details.into_iter().map(|line| {
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(p.muted)
                                                            .child(line)
                                                    })),
                                            )
                                        })
                                        .when_some(exp.note, |box_, note| {
                                            box_.child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(p.warn)
                                                    .child(format!("Note: {note}")),
                                            )
                                        }),
                                )
                            })),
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
